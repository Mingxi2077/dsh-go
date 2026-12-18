import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import fs from 'node:fs/promises';
import { request } from 'node:http';
import { syncBuiltinESMExports } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { AgentHub } from '../agent-host/lib/agents/hub.js';
import { PeerDefaults } from '../agent-host/lib/agents/peer-defaults.js';
import { PeerServer } from '../agent-host/lib/agents/peer-server.js';
import { Peers } from '../agent-host/lib/agents/peers.js';
import { Rooms } from '../agent-host/lib/agents/rooms.js';
import { Node } from '../agent-host/lib/hive/node.js';
import { before, RoomLog } from '../agent-host/lib/hive/room.js';
import { createDshAsk } from '../bridge/dsh-go-bridge/lib/agents/dsh-ask.js';
import { idOf, stage, tick } from './fixtures/room-stage.mjs';

function directory() {
  const root = mkdtempSync(join(tmpdir(), 'dsh-hardening-'));
  return { root, remove: () => rmSync(root, { recursive: true, force: true }) };
}

function alive(pid) {
  try { process.kill(pid, 0); return true; }
  catch (error) { if (error.code !== 'ESRCH') throw error; return false; }
}

async function until(check, timeout = 3000) {
  const deadline = Date.now() + timeout;
  while (!check()) {
    assert.ok(Date.now() < deadline, `Timed out: ${check}`);
    await delay(10);
  }
}

test('shared agent modules and the ACP bundle match byte for byte', () => {
  const host = new URL('../agent-host/lib/', import.meta.url), bridge = new URL('../bridge/dsh-go-bridge/lib/', import.meta.url);
  const files = readdirSync(new URL('agents/', host)).filter(name => !['dsh-ask.js', 'routes.js', 'dsh-ask-mcp.js'].includes(name));
  for (const file of [...files.map(name => `agents/${name}`), 'vendor/agent-backends/agent-backends.mjs']) {
    assert.ok(readFileSync(new URL(file, host)).equals(readFileSync(new URL(file, bridge))), file);
  }
});

async function acp(t, wrapper = false) {
  const { root } = directory(), hub = new AgentHub({ dataRoot: root });
  const agent = join(root, 'agent.cjs'), script = join(root, 'agent.cmd'), pidFile = join(root, 'pids');
  t.after(async () => {
    await hub.dispose();
    // Release fixture processes even when the tree-reaping assertion fails.
    rmSync(agent, { force: true });
    await fs.rm(root, { recursive: true, force: true, maxRetries: 5 });
  });
  writeFileSync(agent, String.raw`
    const pids = [process.pid];
    const hold = 'setInterval(() => { if (!require("node:fs").existsSync("agent.cjs")) process.exit(); }, 50)';
    if (process.argv[2] === 'tree') {
      const worker = require('node:child_process').spawn(process.execPath, ['-e', hold], {stdio:'ignore', windowsHide:true});
      pids.push(worker.pid);
    }
    require('node:fs').writeFileSync('pids', JSON.stringify(pids));
    setInterval(() => { if (!require('node:fs').existsSync('agent.cjs')) process.exit(); }, 50);
    require('node:readline').createInterface({input:process.stdin}).on('line', line => {
      const {id, method} = JSON.parse(line);
      if (method === 'session/cancel') require('node:fs').writeFileSync('cancelled', 'yes');
      const result = method === 'initialize' ? {protocolVersion:1, agentCapabilities:{}} : method === 'session/new' ? {sessionId:'held'} : null;
      if (result) process.stdout.write(JSON.stringify({jsonrpc:'2.0', id, result}) + '\n');
    });
  `);
  if (wrapper) writeFileSync(script, `@echo off\r\n"${process.execPath}" "${agent}" tree\r\n`);
  const { id } = await hub.addCustomAgent({ label: 'Held', command: wrapper ? script : process.execPath, args: wrapper ? [] : [agent] });
  const open = () => hub.start({ backendId: id, target: { kind: 'create', cwd: root } });
  const key = await open();
  const pids = JSON.parse(readFileSync(pidFile));
  return { hub, root, key, pids, open };
}

test('R03 Windows cmd wrapper, real ACP agent and worker terminate together', { skip: process.platform !== 'win32' }, async t => {
  const { hub, key, pids } = await acp(t, true);
  assert.equal(pids.length, 2);
  assert.ok(pids.every(alive));
  await hub.close(key);
  await until(() => !pids.some(alive));
});

test('R09 an ignored ACP cancel ends the turn and allows a fresh live instance', { timeout: 25000 }, async t => {
  const { hub, root, key, pids, open } = await acp(t);
  const events = [];
  assert.equal((await hub.submit(key, { text: 'hold', clientMessageId: 'a' })).accepted, true);
  const { instanceId, activeTurn } = hub.attach(key, message => events.push(...message.events ?? []));
  assert.equal((await hub.cancel(key, 'user', { instanceId, turnToken: activeTurn.turnToken })).outcome, 'confirmed');
  await until(() => existsSync(join(root, 'cancelled')));
  assert.ok(alive(pids[0]));
  await until(() => !hub.liveSessions().length, 20000);
  assert.equal(alive(pids[0]), false);
  assert.equal(events.filter(event => event.type === 'turn.end').length, 1);
  assert.equal(await open(), key);
  assert.equal((await hub.submit(key, { text: 'new', clientMessageId: 'b' })).accepted, true);
});

function fixture(t, options) {
  const { root, remove } = directory(), sessions = [], warnings = [];
  const backend = { id: 'acp:test', open: async () => {
    let send;
    const session = {
      ref: { backendId: backend.id, sessionId: `s${sessions.length}` }, cwd: root, status: 'idle',
      capabilities: {}, history: async () => [], submitted: [],
      subscribe(fn) { send = fn; return () => {}; },
      async submit(input) {
        const turn = this.submitted.push(input.text);
        this.status = 'running';
        send([{ type: 'turn.start', turn }, { type: 'user.message', turn, id: input.clientMessageId, text: input.text }]);
        return { accepted: true };
      },
      finish() { this.status = 'idle'; send([{ type: 'turn.end', turn: this.submitted.length }]); },
      exit() { this.status = 'disposed'; send([{ type: 'session.status', status: 'disposed' }]); },
      async dispose() {},
    };
    sessions.push(session);
    return session;
  } };
  const hub = new AgentHub({ dataRoot: root, logger: { warn: line => warnings.push(line) }, ...options,
    load: async () => ({ claudeBackend: { id: 'claude' }, codexBackend: { id: 'codex' }, ACP_PRESETS: [{}], createAcpBackend: () => backend, inventory: session => session.capabilities.inventory() }) });
  t.after(async () => { await hub.dispose(); remove(); });
  const open = (waitForSlot = false) => hub.start({ backendId: backend.id, target: { kind: 'create', cwd: root }, waitForSlot });
  const submit = (key, text) => hub.submit(key, { text, clientMessageId: text }, 'followup');
  return { hub, open, sessions, warnings, root, submit };
}

async function lock(path) {
  if (process.platform !== 'win32') {
    renameSync(path, `${path}.saved`);
    mkdirSync(path);
    return () => { rmdirSync(path); renameSync(`${path}.saved`, path); };
  }
  const child = spawn('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
    '$f=[IO.File]::Open($env:TEST_FILE,"Open","ReadWrite","None"); [Console]::WriteLine("locked"); [Console]::ReadLine(); $f.Dispose()'],
    { windowsHide: true, env: { ...process.env, TEST_FILE: path } });
  const exit = once(child, 'exit');
  const ready = await Promise.race([once(child.stdout, 'data'), exit]);
  assert.equal(String(ready[0]).trim(), 'locked');
  return async () => { child.stdin.end('\n'); await exit; };
}

test('R01 a locked journal or cursor cannot trigger attachment GC or rewrite another journal', async () => {
  const { root, remove } = directory(), hive = join(root, 'hive'), dir = join(root, 'rooms', 'room1', 'files');
  mkdirSync(hive); mkdirSync(dir, { recursive: true });
  const log = new RoomLog('local');
  const record = log.draft({ by: 'you', open: { title: 'kept' } });
  const line = JSON.stringify({ room: 'room1', record }) + '\n';
  const files = { 'rooms.jsonl': line + line, 'talk.jsonl': '{}\n\n', 'state.json': '{}' };
  for (const [name, bytes] of Object.entries(files)) writeFileSync(join(hive, name), bytes);
  writeFileSync(join(dir, 'data'), 'attachment');
  try {
    for (const name of Object.keys(files)) {
      const warnings = [], unlock = await lock(join(hive, name));
      try {
        const rooms = new Rooms({ node: new Node('local'), peers: new Peers([]), dataRoot: root, logger: { warn: line => warnings.push(line) } });
        await rooms.ready;
        await assert.rejects(rooms.open({ agents: ['a'], text: 'blocked' }), /EISDIR|EPERM|EACCES|EBUSY/);
        await rooms.dispose();
        assert.ok(warnings.some(line => line.includes(name)), warnings.join('\n'));
        assert.equal(readFileSync(join(dir, 'data'), 'utf8'), 'attachment');
      } finally { await unlock(); }
      for (const [file, bytes] of Object.entries(files)) assert.equal(readFileSync(join(hive, file), 'utf8'), bytes);
    }
  } finally { remove(); }
});

test('R02 automatic retirement skips a locked part, removes its siblings and retries on shutdown', async t => {
  const { hub, root, open, sessions, warnings } = fixture(t);
  const key = await open();
  const part = name => join(root, '.dsh-go', 'uploads', `.${hub.putFile(key, { name, data: 'YQ==', more: true }).upload}.part`);
  const first = part('busy'), other = part('free'), unlock = await lock(first);
  try {
    sessions[0].exit();
    await until(() => warnings.some(line => /upload cleanup/.test(line)));
    assert.equal(existsSync(first), true);
    assert.equal(existsSync(other), false);
  } finally { await unlock(); }
  await hub.dispose();
  assert.equal(existsSync(first), false);
});

test('R03 session teardown errors are reported with the session and error code', async t => {
  const { hub, open, sessions, warnings } = fixture(t);
  const key = await open();
  sessions[0].dispose = async () => { throw Object.assign(new Error('cleanup failed'), { code: 'EBUSY' }); };
  await hub.close(key);
  assert.ok(warnings.some(line => line.includes(key) && line.includes('EBUSY')));
});

test('R04 room writes reject on actual disk errors and the queue still advances', async t => {
  const s = await stage(t, ['a'], () => 'PASS');
  const log = join(s.dataRoot, 'hive', 'rooms.jsonl'), open = () => s.rooms.open({ agents: ['a'], text: 'start' });
  mkdirSync(log);
  await assert.rejects(open(), /EISDIR|EPERM|EACCES/);
  await s.settle();
  rmdirSync(log);
  const room = await open();
  await s.settle();
  assert.ok(readFileSync(log, 'utf8').includes(room));
  const unlock = await lock(log);
  try {
    const [key] = s.sessions.keys();
    await Promise.all([
      s.rooms.say({ room, text: 'speak' }), s.rooms.add({ room, title: 'do' }),
      s.rooms.work(key, { room, add: { title: 'agent task' } }),
      s.rooms.post(key, `room/${room}`, 'agent message'),
    ]
      .map(op => assert.rejects(op, /EISDIR|EPERM|EACCES|EBUSY/)));
    await s.settle();
  } finally { await unlock(); }
  await s.rooms.say({ room, text: 'saved' });
  assert.ok(readFileSync(log, 'utf8').includes('saved'));
  await s.settle();
});

function peerFixture() {
  const opened = Promise.withResolvers(), release = Promise.withResolvers(), claims = [], delivered = [];
  const driver = {
    owns: () => true, agents: async () => [{ id: 'b' }],
    describe: key => key.includes('/') ? { key, label: key, cwd: '/work' } : undefined,
    open: async () => { opened.resolve(); return release.promise; }, unclaim: key => claims.push(key),
    idle: () => true, deliver: async key => { delivered.push(key); return { accepted: true }; },
  };
  const peers = new Peers([driver]);
  const send = (to, signal) => peers.call('a/1', 'send', { to, message: 'question' }, signal);
  return { peers, send, opened, release, claims, delivered };
}

test('R05 duplicate wait rejects without replacing the first waiter', async () => {
  const { peers, send } = peerFixture();
  await send('b/1');
  const first = peers.call('a/1', 'wait');
  await assert.rejects(peers.call('a/1', 'wait'), /already waiting/);
  peers.ended('a/1');
  assert.match(await first, /turn is over/);
});

for (const cause of ['abort', 'close', 'replace']) test(`R06 ${cause} during reach releases the claim and does not deliver`, async () => {
  const { peers, send, opened, release, claims, delivered } = peerFixture(), abort = new AbortController();
  const sending = send('b', abort.signal);
  await opened.promise;
  if (cause === 'abort') abort.abort();
  else if (cause === 'close') peers.gone('a/1');
  else { peers.ended('a/1'); peers.started('a/1'); }
  release.resolve('b/1');
  await assert.rejects(sending, /abort|turn is over/i);
  assert.deepEqual(claims.filter(key => key === 'b/1'), ['b/1']);
  assert.deepEqual(delivered, []);
  assert.equal(peers.expects('a/1'), false);
});

test('R06 closing a peer loan cancels an HTTP call still opening its target', async () => {
  const { root, remove } = directory(), { peers, opened, release, claims, delivered } = peerFixture();
  const server = new PeerServer(peers, root);
  try {
    const caller = await server.lend(); caller.bind('a/1');
    const endpoint = JSON.parse(readFileSync(caller.server.args[1]));
    const response = splitPost(endpoint, { tool: 'send', args: { to: 'b', message: '中文' } });
    await opened.promise;
    caller.end(); release.resolve('b/1');
    assert.equal((await response).status, 400);
    assert.deepEqual(claims, ['b/1']);
    assert.deepEqual(delivered, []);
  } finally { await server.close(); remove(); }
});

test('R07 stop invalidates pending opening and directed wakes even after resume', async t => {
  const s = await stage(t, ['a'], () => 'PASS'), release = Promise.withResolvers(), opened = Promise.withResolvers();
  const open = s.peers.open.bind(s.peers);
  s.peers.open = async (...args) => { opened.resolve(); await release.promise; return open(...args); };
  const room = await s.rooms.open({ agents: ['a'], text: 'old opening' });
  await opened.promise;
  await s.rooms.say({ room, to: 'a', text: 'old directed' });
  await s.rooms.stop({ room });
  await s.rooms.say({ room, to: 'a', text: 'after stop' });
  release.resolve();
  await s.settle();
  const [session] = s.sessions.values();
  assert.equal(session.heard.length, 1);
  assert.match(session.heard[0], /^The person says to you .*after stop/s);
});

test('R07 a member address resolving across stop cannot deliver an old peer ask', async t => {
  const s = await stage(t, ['a', 'b'], () => 'PASS'), key = await s.open('a');
  const view = await s.rooms.work(key, { title: 'two', with: ['b'] });
  const room = /room\/(\w+)/.exec(view)[1];
  const opened = Promise.withResolvers(), release = Promise.withResolvers(), open = s.peers.open.bind(s.peers);
  s.peers.open = async (...args) => { opened.resolve(); await release.promise; return open(...args); };
  const sending = s.peers.call(key, 'send', { to: 'b', message: 'old ask' });
  await opened.promise;
  await s.rooms.stop({ room });
  release.resolve();
  await assert.rejects(sending, /stopped|paused/);
  await s.settle();
  assert.deepEqual(s.sessions.get('b/2').heard, []);
  assert.equal(s.peers.expects(key), false);
});

test('R08 an old made check cannot finish a newly acquired task', async t => {
  const s = await stage(t, ['a'], () => 'PASS'), key = await s.open('a');
  s.peers.started(key);
  const work = args => s.rooms.work(key, args);
  const view = await work({ title: 'work', add: [{ title: 'one' }, { title: 'two' }] });
  await work({ take: idOf(view, 'one') });
  const entered = Promise.withResolvers(), release = Promise.withResolvers();
  const stat = fs.stat;
  fs.stat = async (...args) => { entered.resolve(); await release.promise; return stat(...args); };
  syncBuiltinESMExports();
  try {
    const done = work({ done: 'old result', made: ['made.txt'] });
    await entered.promise;
    await work({ drop: 'release' });
    await work({ take: idOf(view, 'two') });
    release.resolve();
    await assert.rejects(done, /task|changed|finish/);
    assert.match(await work({}), /"two": yours/);
  } finally { release.resolve(); fs.stat = stat; syncBuiltinESMExports(); }
});

test('R10 increasing maxLive wakes an already blocked start', { timeout: 4000 }, async t => {
  const { hub, open, submit } = fixture(t, { maxLive: 1 });
  await submit(await open(), 'busy');
  const waiting = open(true);
  await tick();
  assert.equal(hub.liveSessions().length, 1);
  await hub.settings({ maxLive: 2 });
  assert.equal(await waiting, 'acp:test/s1');
});

test('R11 reservations cap simultaneous sends and failed or aborted opens refund the budget', async () => {
  const { send, opened, release } = peerFixture(), abort = new AbortController();
  await assert.rejects(send('missing'), /there is no/);
  const pending = send('b', abort.signal);
  await opened.promise;
  const batch = await Promise.allSettled(Array.from({ length: 22 }, (_, i) => send(`b/${i}`)));
  assert.equal(batch.filter(row => row.status === 'fulfilled').length, 19);
  abort.abort(); release.resolve('b/new');
  await assert.rejects(pending, /abort/i);
  await send('b/new');
  await assert.rejects(send('b/last'), /20 asks/);
});

test('R12 a stale interrupt preserves the current follow-up queue', async t => {
  const { hub, open, sessions, submit } = fixture(t), key = await open();
  await submit(key, 'old');
  const { instanceId, activeTurn } = hub.attach(key, () => {});
  sessions[0].finish();
  await submit(key, 'current'); await submit(key, 'queued');
  assert.equal((await hub.cancel(key, 'interrupt', { instanceId, turnToken: activeTurn.turnToken })).outcome, 'skipped');
  sessions[0].finish();
  await tick();
  assert.deepEqual(sessions[0].submitted, ['old', 'current', 'queued']);
});

test('R13 concurrent defaults survive restart and failed writes never become visible', async t => {
  const { root, remove } = directory(); t.after(remove);
  const defaults = new PeerDefaults(root), restart = new PeerDefaults(root);
  await Promise.all(['a', 'b', 'c'].map(agent => defaults.keep({ [agent]: { model: agent } })));
  for (const agent of ['a', 'b', 'c']) assert.deepEqual(await restart.of(agent), { model: agent });
  const path = join(root, 'hive', 'defaults.json');
  rmSync(path); mkdirSync(path);
  await assert.rejects(defaults.keep({ a: { model: 'lost' } }));
  assert.deepEqual(await defaults.of('a'), { model: 'a' });
});

async function splitPost({ url, token }, data) {
  const bytes = Buffer.from(JSON.stringify(data)), split = bytes.indexOf('中') + 1;
  assert.ok(split > 0);
  const req = request(url, { method: 'POST', headers: { authorization: `Bearer ${token}` } });
  const response = once(req, 'response');
  req.write(bytes.subarray(0, split));
  await delay(25);
  req.end(bytes.subarray(split));
  const [res] = await response;
  const chunks = [];
  for await (const chunk of res) chunks.push(chunk);
  return { status: res.statusCode, ...JSON.parse(Buffer.concat(chunks).toString()) };
}

test('R14 peer and bridge requests decode split UTF-8 once and enforce byte limits', async () => {
  const { root, remove } = directory(), home = process.env.DSH_HOME;
  process.env.DSH_HOME = root;
  const server = new PeerServer({ call: async (_key, _tool, args) => args.message }, root);
  let prompt;
  const bridge = createDshAsk(() => ({
    state: async () => ({ cursor: 0 }), prompt: async ({ content }) => { prompt = content[0].text; },
    wait: async () => ({ reason: 'input-required', output: { records: [] } }),
  }));
  try {
    const caller = await server.lend(); caller.bind('a/1');
    const peer = JSON.parse(readFileSync(caller.server.args[1])), ask = JSON.parse((await bridge.publish()).body);
    const text = '分块中文😀';
    assert.deepEqual(await splitPost(peer, { tool: 'send', args: { message: text } }), { status: 200, text });
    const data = { key: 'agent', sessionId: 'test', cwd: root, prompt: text };
    assert.equal((await splitPost(ask, data)).status, 200);
    assert.equal(prompt, text);
    assert.equal((await splitPost(peer, { args: { message: '中'.repeat(180000) } })).status, 413);
    assert.equal((await splitPost(ask, { ...data, prompt: '中'.repeat(90000) })).status, 413);
    caller.end();
  } finally {
    if (home === undefined) delete process.env.DSH_HOME; else process.env.DSH_HOME = home;
    await Promise.all([server.close(), bridge.close()]); remove();
  }
});

test('R15 saving a nested instruction link replaces only its in-workspace target', async t => {
  const { hub, root, open, sessions } = fixture(t), key = await open();
  const workspace = join(root, 'work'), dir = join(workspace, '.claude'), file = join(workspace, 'AGENTS.md');
  const link = join(dir, 'CLAUDE.md'), outside = join(root, 'outside.md');
  sessions[0].cwd = workspace;
  sessions[0].capabilities.inventory = async () => ({ instructionFiles: [{ path: link }] });
  mkdirSync(dir, { recursive: true }); writeFileSync(file, 'before'); writeFileSync(outside, 'untouched');
  symlinkSync('../AGENTS.md', link, 'file');
  await hub.inventory(key);
  hub.saveInstructionFile(key, link, 'saved');
  assert.ok(lstatSync(link).isSymbolicLink());
  assert.equal(readFileSync(file, 'utf8'), 'saved');
  rmSync(link); symlinkSync(outside, link, 'file');
  assert.throws(() => hub.saveInstructionFile(key, link, 'wrong'), /outside/);
  assert.ok(lstatSync(link).isSymbolicLink());
  assert.equal(readFileSync(outside, 'utf8'), 'untouched');
});

test('R16 timeout terminates a stuck manager and a new install gets its own deadline', { timeout: 15000 }, async t => {
  const { root, hub } = fixture(t, { installTimeoutMs: 800 });
  const node = join(root, 'bin', process.platform === 'win32' ? 'node.exe' : 'node');
  const cli = join(root, 'lib', 'node_modules', 'npm', 'bin'), record = join(root, 'managers');
  mkdirSync(join(root, 'bin')); mkdirSync(cli, { recursive: true });
  symlinkSync(process.execPath, node, 'file');
  writeFileSync(join(cli, 'npm-cli.js'), `
    if (process.argv[2] === 'config') { console.log('undefined'); return; }
    require('node:fs').appendFileSync(${JSON.stringify(record)}, process.pid + '\\n');
    process.on('SIGTERM', () => {});
    setInterval(() => { if (!require('node:fs').existsSync(__filename)) process.exit(); }, 100);
  `);
  const realNode = process.execPath;
  try {
    process.execPath = node;
    for (let n = 1; n <= 2; n++) {
      const result = await hub.install('codex');
      assert.equal(result.ok, false);
      assert.match(result.tail.join('\n'), /timed out/);
      const pids = readFileSync(record, 'utf8').trim().split('\n').map(Number);
      assert.equal(pids.length, n);
      assert.ok(!pids.some(alive));
    }
  } finally { process.execPath = realNode; }
});

test('R17 RoomLog bounds 10000 chats while retaining attachments, controls and task branches', () => {
  const log = new RoomLog('writer');
  const put = body => {
    const record = log.draft({ by: 'a', ...body });
    assert.equal(log.know(record), true);
    return record;
  };
  const task = put({ add: { id: 't1', title: 'build' } });
  const kept = [
    task,
    put({ open: { title: 'long' } }),
    put({ say: 'opening', start: true }),
    put({ say: 'reply', about: 't1' }),
    put({ say: 'resume', paused: false }),
    put({ task: 't1', on: task.id, change: { state: 'done', result: 'one' } }),
    put({ task: 't1', on: task.id, change: { state: 'done', result: 'two' } }),
  ];
  const board = log.board();
  let first;
  for (let i = 0; i < 10_000; i++) {
    if (i % 1000 === 0) kept.push(put({ say: `attachment ${i}`, files: [{ id: `file${i}` }] }));
    const chat = put({ say: `chat ${i}`, to: [], files: [] });
    first ??= chat;
    assert.equal(log.records.size - kept.length, Math.min(i + 1, 500));
  }
  for (const record of kept) assert.equal(log.records.get(record.id), record);
  assert.deepEqual(log.board(), board);
  assert.equal(log.records.has(first.id), false);
  assert.equal(log.has(first.id), true);
  assert.equal(log.know({ ...first }), false);
  assert.deepEqual(log.all().filter(r => r.say?.startsWith('chat ')).map(r => r.say),
    Array.from({ length: 500 }, (_, i) => `chat ${9500 + i}`));
});

test('R17 room implementations are byte-identical in the bridge', () => {
  for (const file of ['hive/room.js', 'agents/rooms.js']) {
    const source = path => readFileSync(new URL(`../${path}/lib/${file}`, import.meta.url));
    assert.deepEqual(source('agent-host'), source('bridge/dsh-go-bridge'), file);
  }
});

test('R17 restored room feed bounds ordinary chat without losing competing task branches', async t => {
  const { root, remove } = directory(), log = new RoomLog('writer'), id = 'test';
  const journal = [];
  const put = body => { const record = log.draft({ by: 'a', ...body }); log.know(record); journal.push(record); return record.id; };
  put({ open: { title: 'long' } });
  const on = put({ add: { id: 't1', title: 'build' } });
  put({ task: 't1', on, change: { state: 'done', result: 'one' } });
  put({ task: 't1', on, change: { state: 'done', result: 'two' } });
  put({ seat: { id: 'a', node: 'writer' } });
  put({ say: 'attachment', to: [], files: [{ id: 'file1' }] });
  put({ say: 'control', to: [], paused: false });
  const chats = Array.from({ length: 800 }, (_, i) => put({ say: `chat ${i}`, to: [] }));
  mkdirSync(join(root, 'hive'));
  writeFileSync(join(root, 'hive', 'rooms.jsonl'), journal.map(record => JSON.stringify({ room: id, record }) + '\n').join(''));
  const node = new Node('local'), rooms = new Rooms({ node, peers: new Peers([]), dataRoot: root });
  t.after(async () => { await rooms.dispose(); remove(); });
  await rooms.ready;
  const replay = new RoomLog('reader');
  const feed = [...node.feed(`t/${id}`).entries.values()].map(([, record]) => record);
  assert.equal(feed.length, journal.length - 300);
  for (const record of feed) replay.know(record);
  assert.deepEqual(replay.all(), log.all());
  assert.deepEqual(replay.board(), log.board());
  assert.equal(replay.about.title, 'long');
  assert.equal(replay.all().filter(row => row.say?.startsWith('chat ')).length, 500);
  assert.equal(replay.all().at(-1).say, 'chat 799');
  const history = await rooms.read('room/test/a', 'room/test', { before: chats[200], count: 1 });
  assert.match(history, /chat 199$/);
});

test('H5-03 RoomLog and Feed keep the latest 500 chats in every delivery order', async t => {
  const time = Date.now();
  const kept = [
    { open: { title: 'history' } },
    { seat: { id: 'a', node: 'writer' } },
    { say: 'opening', start: true },
    { say: 'attachment', files: [{ id: 'file1' }] },
    { say: 'control', paused: false },
    { add: { id: 't1', title: 'build' } },
    { task: 't1', on: 'k5', change: { state: 'done', result: 'one' } },
    { task: 't1', on: 'k5', change: { state: 'done', result: 'two' } },
  ].map((body, i) => ({ id: `k${i}`, at: [i, 'writer'], by: 'a', to: [], time, ...body }));
  const chats = Array.from({ length: 1000 }, (_, i) => ({
    id: `m${i + 1}`, at: [i + 10, 'writer'], time, by: 'a', to: [], say: `chat ${i + 1}`,
  }));
  const expected = [...kept, ...chats.slice(500)];
  for (const [order, batch] of [
    ['ascending', chats],
    ['descending', [...chats].reverse()],
    ['delayed', [...chats.slice(500), ...chats.slice(0, 500)]],
  ]) await t.test(order, async t => {
    const log = new RoomLog('reader'), journal = [...kept, ...batch];
    for (const record of journal) assert.equal(log.know(record), true);
    assert.equal(log.all().at(-1).say, 'chat 1000');
    assert.deepEqual(log.all(), expected);
    assert.equal(log.know({ ...chats[0] }), false);
    assert.equal(log.know({ ...chats[999] }), false);
    assert.deepEqual(log.cursor('m1'), { id: 'm1', at: [10] });

    const { root, remove } = directory();
    mkdirSync(join(root, 'hive'));
    writeFileSync(join(root, 'hive', 'rooms.jsonl'), journal.map(record => JSON.stringify({ room: 'test', record }) + '\n').join(''));
    const node = new Node('local'), rooms = new Rooms({ node, peers: new Peers([]), dataRoot: root });
    t.after(async () => { await rooms.dispose(); remove(); });
    await rooms.ready;
    const feed = [...node.feed('t/test').entries.values()].map(([, record]) => record);
    assert.deepEqual(feed.sort(before), expected);
    const read = before => rooms.read('room/test/a', 'room/test', { count: 1, before });
    assert.equal(await read(), '#m1000 a: chat 1000');
    assert.equal(await read('m1000'), '#m999 a: chat 999');
    assert.equal(await read('m500'), '#m499 a: chat 499');
  });
});

test('H5-03 RoomLog uses the id tie-breaker at the chat cutoff', () => {
  const log = new RoomLog('reader');
  const chat = id => ({ id, at: [1, 'writer'], say: id });
  for (let i = 0; i < 499; i++) log.know(chat(`z${i}`));
  for (const id of ['b', 'a', 'c']) log.know(chat(id));
  assert.equal(log.records.size, 500);
  assert.equal(log.all()[0].id, 'c');
  assert.equal(log.know(chat('a')), false);
});
