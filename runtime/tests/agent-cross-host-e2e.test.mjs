// One server.js process per computer. IPC controls the fixture's turn boundaries and
// observes delivery; the only route between agents is the paired Gateway's hive stream.
import assert from 'node:assert/strict';
import { fork, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdirSync, mkdtempSync, rmSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { test } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { AGENTS_CHANNEL_PATH, AGENTS_ROOT } from '../agent-host/lib/agents/routes.js';
import { dialGateway, parseLink } from '../agent-host/lib/gateway/gateway.js';
import { generateKey } from '../agent-host/lib/gateway/noise.js';
import { startAgentHost } from '../agent-host/lib/server.js';

const loopback = '127.0.0.1';
const timeout = { timeout: 30_000 };

async function until(check) {
  for (const deadline = Date.now() + 8000; ;) {
    const found = await check();
    if (found) return found;
    if (Date.now() >= deadline) throw new Error(`timed out: ${check}`);
    await sleep(15);
  }
}

// Start watching at spawn: a child can exit before teardown, or never acknowledge close.
function shutdown(child, name, grace, request) {
  const exited = new Promise(resolve => child.once('exit', resolve));
  let stopping;
  return () => stopping ??= (async () => {
    const timer = setTimeout(() => child.kill('SIGKILL'), grace);
    try {
      if (child.exitCode === null && child.signalCode === null) request();
    } finally {
      await exited;
      clearTimeout(timer);
    }
    assert.equal(child.exitCode, 0, `${name} exit: ${child.signalCode ?? child.exitCode}`);
  })();
}

// The test parent owns the actual stdio process so it can reap it even if the Host
// is killed. Only the Host speaks MCP, using the server lent to this session.
function tools(key, server) {
  process.send({ mcp: key, server });
  let id = 0;
  return {
    async call(name, args) {
      const reply = once(process, `line:${key}`, { signal: AbortSignal.timeout(5000) });
      const line = JSON.stringify({ jsonrpc: '2.0', id: ++id, method: 'tools/call', params: { name, arguments: args } });
      process.send({ mcp: key, line });
      const { result } = JSON.parse((await reply)[0]);
      const text = result.content[0].text;
      assert(!result.isError, text);
      return text;
    },
    close() { if (process.connected) process.send({ mcp: key, end: true }); },
  };
}

async function computer(name) {
  const { codexBackend } = await import('../agent-host/lib/vendor/agent-backends/agent-backends.mjs');
  const runs = [], pending = new Map();
  let next = 0, opening, closing;
  codexBackend.detect = async () => ({ installed: name !== 'P', auth: 'ok' });
  codexBackend.open = async ({ cwd }, { mcpServers }) => {
    assert.notEqual(name, 'P');
    const sessionId = String(++next), key = `codex/${sessionId}`;
    if (opening) await opening.promise;
    if (closing) throw new Error('host closing');
    const peers = name === 'A' && tools(key, mcpServers.find(server => server.name === 'peers'));
    let emit, turn = 0;
    function finish(text, kind = 'completed') {
      pending.delete(key);
      session.status = 'idle';
      emit([{ type: 'assistant.message', turn, blocks: [{ type: 'text', text }] }, { type: 'turn.end', turn, reason: { kind } }]);
    }
    const session = {
      ref: { backendId: 'codex', sessionId }, cwd, status: 'idle',
      history: async () => [{ type: 'session.ready', sessionId, cwd }],
      subscribe(listener) { emit = listener; return () => { emit = undefined; }; },
      capabilities: { permissions: { respond(requestId, decision) {
        assert.equal(requestId, 'read-file');
        assert.deepEqual(decision, { kind: 'allow-once' });
        emit([{ type: 'permission.settled', requestId, outcome: decision.kind }]);
        finish('result:approve');
      } } },
      async submit({ text, clientMessageId }) {
        session.status = 'running';
        runs.push({ key, text });
        emit([{ type: 'turn.start', turn: ++turn }, { type: 'user.message', turn, id: clientMessageId, text }]);
        if (name === 'B') {
          const task = /\n\ntask:(\w+)\n\n/.exec(text)[1];
          if (task === 'approve') {
            session.status = 'requires-action';
            emit([{ type: 'permission.request', request: { requestId: 'read-file', toolName: 'Read',
              options: [{ id: 'once', kind: 'allow-once' }, { id: 'no', kind: 'reject' }] } }]);
          } else pending.set(key, () => finish(`result:${task}`));
        } else if (text.startsWith('task:')) {
          const to = await until(async () => /- (codex@\w+):/.exec(await peers.call('peers', {}))?.[1]);
          finish(await peers.call('send', { to, message: text }));
        } else if (text.startsWith('cancel:')) {
          finish(await peers.call('send', { cancel: text.slice(7) }));
        } else finish('received');
        return { accepted: true };
      },
      async cancel() { finish('obsolete', 'interrupted'); return { outcome: 'confirmed' }; },
      async dispose() { if (peers) peers.close(); },
    };
    return session;
  };

  const service = await startAgentHost({
    host: loopback, port: 0, dataRoot: join(process.cwd(), 'data'),
    gateway: { name, listen: { host: loopback, port: 0, discoveryPort: null }, discovery: { targets: [] }, backoff: { min: 100, max: 250 } },
    dsh: { home: process.cwd(), env: { PATH: '' } },
  });
  function release() {
    opening?.resolve();
    opening = undefined;
  }
  function close() {
    release();
    return closing ??= service.close();
  }
  if (!process.connected) return close();
  process.once('disconnect', close);
  const { gateway } = service, node = gateway.node();
  const url = new URL(service.url), token = url.searchParams.get('token');
  // Prime only the fixture's detection before the first discovery, never a system CLI scan.
  async function list() {
    const res = await fetch(`${url.origin}${AGENTS_ROOT}?only=[%22codex%22]&wsl=0`, { headers: { authorization: `Bearer ${token}` } });
    assert.equal(res.status, 200);
    return res.json();
  }
  await list();
  const received = [], here = new Map(), talk = [];
  const heard = node.onMessage;
  node.onMessage = (from, body) => { received.push(body); heard(from, body); };
  const actions = {
    clients: async key => (await list()).live.find(row => row.key === key).clients,
    pair: async () => (await gateway.pair()).pairing.link,
    join: async link => { await gateway.join(link); },
    watch: id => { node.subscribe(`${id}/hive`, {}, entries => {
      for (const [, body] of entries) if (body.here) here.set(id, body.here);
    }); },
    follow: id => { node.subscribe(`${id}/talk`, {}, entries => talk.push(...entries.map(([, body]) => body))); },
    hold: () => { opening ??= Promise.withResolvers(); },
    release,
    queued: id => node.feeds.get(`to/${id}`)?.after(0).map(([, body]) => body),
    state: () => ({ links: [...node.links.keys()], online: gateway.state().devices.filter(d => d.online).map(d => d.name),
      here: Object.fromEntries(here), received, runs, talk, opened: next }),
    finish: key => pending.get(key)(),
    replay: ({ to, body }) => node.send(to, body),
    close,
  };
  process.on('message', async ({ op, arg, mcp, line }) => {
    if (mcp) return process.emit(`line:${mcp}`, line);
    const value = await actions[op](arg);
    if (!process.connected) return;
    if (op === 'close') process.disconnect();
    else process.send({ value });
  });
  if (process.connected) process.send({ node: node.id, origin: url.origin, token });
}

async function host(t, name, root) {
  const env = { SystemRoot: process.env.SystemRoot, PATH: '', HOME: root, USERPROFILE: root, APPDATA: root,
    LOCALAPPDATA: root, TMP: root, TEMP: root, TMPDIR: root, DSH_GO_NO_HOST_ENV_PROBE: '1' };
  const options = { cwd: root, windowsHide: true, env };
  const child = fork(new URL(import.meta.url), ['--computer', name], { ...options, execArgv: [] });
  const servers = new Map();
  const stopHost = shutdown(child, name, 3000, () => {
    if (child.connected) child.send({ op: 'close' });
  });
  child.on('message', message => {
    const { mcp, server, line, end } = message;
    if (!mcp) return child.emit('reply', message);
    if (server) {
      const proc = spawn(server.command, server.args, { ...options, stdio: ['pipe', 'pipe', 'inherit'] });
      const lines = createInterface({ input: proc.stdout });
      lines.on('line', line => { if (child.connected) child.send({ mcp, line }); });
      const stop = shutdown(proc, 'MCP', 1000, () => { if (!proc.stdin.writableEnded) proc.stdin.end(); });
      servers.set(mcp, { proc, stop });
    } else if (end) servers.get(mcp).proc.stdin.end();
    else servers.get(mcp).proc.stdin.write(line + '\n');
  });
  async function call(op, arg) {
    const reply = once(child, 'reply', { signal: AbortSignal.timeout(6000) });
    child.send({ op, arg });
    return (await reply)[0].value;
  }
  async function stop() {
    try { await stopHost(); }
    finally {
      const results = await Promise.allSettled([...servers.values()].map(server => server.stop()));
      for (const result of results) if (result.status === 'rejected') throw result.reason;
    }
  }
  t.after(stop);
  const [{ node, origin, token }] = await once(child, 'reply', { signal: AbortSignal.timeout(8000) });
  const mcpPids = () => [...servers.values()].map(server => server.proc.pid);
  return { root, node, origin, token, pid: child.pid, mcpPids, call, stop, state: () => call('state') };
}

async function channel(t, { origin, token }) {
  const socket = new WebSocket(origin + AGENTS_CHANNEL_PATH, { headers: { authorization: `Bearer ${token}` } });
  const frames = [];
  socket.onmessage = event => frames.push(JSON.parse(event.data));
  const close = async () => {
    if (socket.readyState === WebSocket.CLOSED) return;
    const closed = once(socket, 'close', { signal: AbortSignal.timeout(1500) });
    socket.close();
    await closed;
  };
  t.after(close);
  await until(() => frames.some(frame => frame.op === 'ready'));
  let id = 0;
  async function request(op, args) {
    const requestId = ++id;
    socket.send(JSON.stringify({ op, id: requestId, ...args }));
    const reply = await until(() => frames.find(frame => frame.id === requestId));
    assert(reply.ok, `${op}: ${reply.error?.message}`);
    return reply.result;
  }
  return { close, request, events: key => frames.filter(frame => frame.op === 'events' && frame.key === key).flatMap(frame => frame.events) };
}

async function pair(listener, dialer, via) {
  const link = await listener.call('pair');
  await dialer.call('join', via ? await via(link) : link);
  await until(async () => (await listener.state()).links.includes(dialer.node) && (await dialer.state()).links.includes(listener.node));
}

// Keep the encrypted bytes opaque. When offline, hold redials before their handshake.
async function forward(t, connect) {
  const sockets = new Set();
  let outage;
  const server = net.createServer(async socket => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => socket.destroy());
    if (outage) await outage.promise;
    if (socket.destroyed) return;
    const other = connect();
    socket.on('close', () => other.destroy());
    other.on('error', () => socket.destroy());
    other.on('close', () => socket.destroy());
    socket.pipe(other).pipe(socket);
  });
  server.listen(0, loopback);
  await once(server, 'listening');
  const disconnect = () => { for (const socket of sockets) socket.destroy(); };
  t.after(async () => {
    const closed = once(server, 'close');
    server.close();
    disconnect();
    outage?.resolve();
    await closed;
  });
  return {
    port: server.address().port,
    cut() { outage = Promise.withResolvers(); disconnect(); },
    resume() { outage.resolve(); outage = undefined; },
  };
}

async function approver(t, b) {
  const link = parseLink(await b.call('pair'));
  const { wire, reply } = await dialGateway({ addresses: link.addresses, identity: generateKey(),
    hostKey: Buffer.from(link.publicKey, 'base64url'), hello: { name: 'UI', platform: 'android', pair: link.secret } });
  t.after(() => wire.close());
  const { port } = await forward(t, () => wire.open('agents'));
  return channel(t, { origin: `http://${loopback}:${port}`, token: reply.token });
}

async function setup(context, { relay = false, interrupt = false } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'cross-host-'));
  const cleanup = [() => rmSync(root, { recursive: true, force: true })];
  const t = { after: action => cleanup.push(action) };
  context.after(() => cleanup.reduceRight((done, action) => done.finally(action), Promise.resolve()));
  const start = name => { const dir = join(root, name); mkdirSync(dir); return host(t, name, dir); };
  const [a, b, p] = await Promise.all([start('A'), start('B'), relay && start('P')]);
  let proxy;
  if (p) { await pair(a, p); await pair(b, p); }
  else if (interrupt) await pair(a, b, async link => {
    const port = Number(parseLink(link).addresses[0].split(':')[1]);
    proxy = await forward(t, () => net.connect(port, loopback));
    return link.replace(/&a=.*$/, `&a=${loopback}:${proxy.port}`);
  });
  else await pair(a, b);
  await a.call('watch', b.node);
  const ui = await channel(t, a);
  const { key, instanceId } = await ui.request('open', { backend: 'codex', target: { kind: 'create' } });
  const submit = async text => {
    const result = await ui.request('submit', { key, input: { text, clientMessageId: text } });
    assert(result.accepted);
  };
  async function ask(task, remote = b) {
    await submit(`task:${task}`);
    const run = await until(async () => (await remote.state()).runs.find(row => row.text.includes(`\n\ntask:${task}\n\n`)));
    assert(run.text.includes(`${key}@`));
    const { ask: opened, to } = (await remote.state()).received.find(body => body.text === `task:${task}`);
    assert.equal(to, 'codex');
    await until(async () => (await a.state()).received.some(body => body.to === run.key && body.opened === opened));
    return { id: opened, target: run.key, task };
  }
  async function delivered({ id, target, task }, remote = b) {
    const localId = id.slice(id.lastIndexOf('.') + 1);
    const expected = ` answered ${localId}:\n\nresult:${task}`;
    await until(async () => (await a.state()).runs.some(row => row.key === key && row.text.endsWith(expected)));
    const state = await remote.state();
    assert.equal(state.runs.filter(run => run.text.includes(`task:${task}\n`)).length, 1);
    const local = await a.state(), here = local.here[remote.node];
    const answer = local.received.find(body => body.answer === id);
    assert.equal(answer.state, 'answered');
    assert.equal(answer.text, `result:${task}`);
    const matches = events => events.filter(e => e.type === 'user.message' && e.text.endsWith(expected));
    const check = view => {
      assert.equal(view.instanceId, instanceId);
      assert.equal(matches(view.events).length, 1);
      assert(matches(view.events)[0].text.includes(`(${target}@${here.id})`));
    };
    return check;
  }
  async function complete(job, remote = b) {
    await remote.call('finish', job.target);
    const check = await delivered(job, remote);
    await until(() => ui.events(key).some(e => e.text?.endsWith(`result:${job.task}`)));
    check(await ui.request('attach', { key }));
  }
  return { root, t, a, b, p, proxy, ui, key, submit, ask, delivered, complete };
}

if (process.argv[2] === '--computer') await computer(process.argv[3]);
else {
  test('cross-host: shutdown waits for exit even when a child ignores EOF', timeout, async () => {
    const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { windowsHide: true });
    const stop = shutdown(child, 'held', 100, () => child.stdin.end());
    await assert.rejects(stop(), /held exit: SIGKILL/);
    assert.throws(() => process.kill(child.pid, 0), { code: 'ESRCH' });
  });

  test('cross-host: teardown releases a held open and reaps both hosts and MCP', timeout, async t => {
    const { root, a, b, submit } = await setup(t);
    await b.call('hold');
    await submit('task:held');
    await until(async () => (await b.state()).opened === 1);
    const mcp = a.mcpPids();
    assert.equal(mcp.length, 1);
    t.after(() => {
      for (const pid of [a.pid, b.pid, ...mcp]) assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });
      assert(!existsSync(root));
    });
  });

  test('cross-host: paired computers execute and deliver the answer to the originating session', timeout, async t => {
    const { ask, complete } = await setup(t);
    await complete(await ask('direct'));
  });

  test('cross-host: through a third computer, then directly after it leaves', timeout, async context => {
    const { a, b, p, ask, complete } = await setup(context, { relay: true });
    assert.deepEqual((await a.state()).links, [p.node]);
    assert.deepEqual((await b.state()).links, [p.node]);
    await p.call('follow', a.node);
    await p.call('follow', b.node);
    await complete(await ask('relayed'));
    const synced = await until(async () => {
      const { talk } = await p.state();
      return talk.length >= 2 && talk;
    });
    assert.deepEqual(synced.map(row => row.kind).sort(), ['answer', 'ask']);
    assert.equal(synced[0].ask, synced[1].ask);
    assert.equal((await p.state()).opened, 0);
    await pair(a, b);
    await p.stop();
    await until(async () => (await a.state()).links.length === 1 && (await b.state()).links.length === 1);
    assert.deepEqual((await a.state()).links, [b.node]);
    assert.deepEqual((await b.state()).links, [a.node]);
    await complete(await ask('direct'));
  });

  test('cross-host: the UI can leave during execution and attach after delivery', timeout, async context => {
    const { t, a, b, ui, key, ask, delivered } = await setup(context);
    const job = await ask('background');
    assert.equal(await a.call('clients', key), 1);
    await ui.close();
    await until(async () => await a.call('clients', key) === 0);
    await b.call('finish', job.target);
    const check = await delivered(job);
    const again = await channel(t, a);
    check(await again.request('attach', { key }));
  });

  test('cross-host: approve the published permission over the owning gateway and redeliver its answer', timeout, async context => {
    const { t, a, b, ui, key, ask, delivered } = await setup(context);
    const job = await ask('approve');
    const prompt = await until(async () => (await a.state()).here[b.node]?.sessions.find(s => s.key === job.target)?.asks?.[0]);
    assert.equal(prompt.kind, 'permission');
    assert(!(await a.state()).received.some(body => body.answer));
    const client = await approver(t, b);
    const decision = { key: job.target, ask: prompt.id, option: prompt.options.find(o => o.kind === 'allow-once').id };
    assert.deepEqual(await client.request('ask-answer', decision), {});
    assert.deepEqual(await client.request('ask-answer', decision), { already: true });
    const check = await delivered(job);
    const body = (await a.state()).received.find(row => row.answer === job.id);
    await b.call('replay', { to: a.node, body });
    await until(async () => (await a.state()).received.filter(row => row.answer === job.id).length === 2);
    check(await ui.request('attach', { key }));
    assert.equal((await a.state()).runs.length, 2);
    const { events } = await client.request('attach', { key: job.target });
    assert.deepEqual(events.filter(e => e.type === 'permission.settled').map(e => e.outcome), ['allow-once']);
  });

  test('cross-host: withdraw cancels a running remote turn without waking its caller', timeout, async context => {
    const { t, a, b, ui, key, submit, ask, complete } = await setup(context);
    const job = await ask('cancelled');
    await submit(`cancel:${job.id}`);
    await until(async () => (await b.state()).received.some(body => body.withdraw === job.id));
    const observer = await channel(t, b);
    const view = await until(async () => {
      const snapshot = await observer.request('attach', { key: job.target });
      return snapshot.events.some(e => e.type === 'turn.cancel.receipt') && snapshot;
    });
    assert.equal(view.status, 'idle');
    assert.deepEqual(view.events.filter(e => e.type === 'turn.cancel.receipt').map(e => e.outcome), ['confirmed']);
    await complete(await ask('next'));
    assert(!(await a.state()).received.some(body => body.answer === job.id));
    const { events } = await ui.request('attach', { key });
    assert(!JSON.stringify(events).includes('obsolete'));
  });

  test('cross-host: withdrawing while the remote backend opens must prevent execution', timeout, async context => {
    const { a, b, submit, ask, complete } = await setup(context);
    await b.call('hold');
    await submit('task:abandoned');
    await until(async () => (await b.state()).opened === 1);
    const { ask: id } = (await b.state()).received.find(row => row.ask);
    await submit(`cancel:${id}`);
    await until(async () => (await b.state()).received.some(row => row.withdraw === id));
    await b.call('release');
    // Hub serializes opens: the second turn is a barrier, not a delay hoping the first never ran.
    await complete(await ask('next'));
    assert.deepEqual((await b.state()).runs.map(run => run.key), ['codex/2']);
    assert(!(await a.state()).received.some(row => row.opened === id || row.answer === id));
  });

  test('cross-host: an answer produced offline drains once after automatic TCP redial', timeout, async context => {
    const { a, b, proxy, ui, key, ask, delivered } = await setup(context, { interrupt: true });
    const job = await ask('offline');
    await until(async () => !(await b.call('queued', a.node)).length);
    proxy.cut();
    await until(async () => !(await a.state()).online.length && !(await b.state()).online.length);
    await b.call('finish', job.target);
    assert.deepEqual((await b.call('queued', a.node)).map(row => row.answer), [job.id]);
    assert(!(await a.state()).received.some(body => body.answer));
    proxy.resume();
    await until(async () => (await a.state()).links.includes(b.node) && (await b.state()).links.includes(a.node));
    const check = await delivered(job);
    await until(async () => !(await b.call('queued', a.node)).length);
    check(await ui.request('attach', { key }));
    assert.equal((await a.state()).received.filter(row => row.answer === job.id).length, 1);
  });

  test('cross-host: a new process on the same host fails the old ask and accepts a fresh one', timeout, async context => {
    const { t, a, b, ui, key, ask, complete } = await setup(context);
    const old = await ask('lost');
    const before = (await a.state()).here[b.node];
    await b.stop();
    await until(async () => !(await a.state()).links.length);
    const localId = old.id.slice(old.id.lastIndexOf('.') + 1);
    const failed = e => e.type === 'user.message' && e.text.includes(`could not answer ${localId}:`) && e.text.endsWith('is out of reach');
    assert(!ui.events(key).some(failed));
    const again = await host(t, 'B', b.root);
    assert.notEqual(again.pid, b.pid);
    assert.notEqual(again.node, b.node);
    await a.call('watch', again.node);
    const after = await until(async () => (await a.state()).here[again.node]);
    assert.equal(after.id, before.id);
    await until(() => ui.events(key).some(failed));
    assert.equal((await again.state()).opened, 0);
    await complete(await ask('fresh', again), again);
    const { events } = await ui.request('attach', { key });
    assert.equal(events.filter(failed).length, 1);
    assert.equal((await again.state()).runs.length, 1);
  });
}
