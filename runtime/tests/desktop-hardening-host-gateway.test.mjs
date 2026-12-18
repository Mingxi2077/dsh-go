import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import dgram from 'node:dgram';
import { EventEmitter, once } from 'node:events';
import fs, { mkdir, mkdtemp, readFile, readdir, rm, stat, utimes, writeFile } from 'node:fs/promises';
import { syncBuiltinESMExports } from 'node:module';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { setImmediate as tick, setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { Neighbours } from '../agent-host/lib/agents/neighbours.js';
import { createDsh } from '../agent-host/lib/dsh.js';
import { FIREWALL_QUERY_SCRIPT, parseFirewallState } from '../agent-host/lib/gateway/firewall.js';
import { dialGateway, Gateway, parseLink } from '../agent-host/lib/gateway/gateway.js';
import { generateKey } from '../agent-host/lib/gateway/noise.js';
import { DATA, WINDOW, Wire } from '../agent-host/lib/gateway/wire.js';
import { Node } from '../agent-host/lib/hive/node.js';
import { claimHost } from '../agent-host/lib/instance.js';
import { startAgentHost } from '../agent-host/lib/server.js';

const exec = promisify(childProcess.execFile), windows = process.platform === 'win32';
const host = '127.0.0.1', listen = { host, discoveryPort: null };
const cli = fileURLToPath(new URL('../agent-host/bin/dsh-go-agents.js', import.meta.url));

async function workspace(t) {
  const root = await mkdtemp(join(tmpdir(), 'host-gw-')), undo = [];
  t.after(async () => {
    for (const fn of undo.reverse()) await fn();
    await rm(root, { recursive: true, force: true, maxRetries: 10 });
  });
  return { root, defer: fn => undo.push(fn) };
}

async function tcp(defer, accept) {
  const server = net.createServer(accept).listen(0, host);
  await once(server, 'listening');
  defer(() => server.close());
  return server.address().port;
}

async function until(check) {
  for (const end = Date.now() + 5000; !check(); await delay(10)) assert(Date.now() < end, `timeout: ${check}`);
}

test('G1-01: a busy owner keeps the directory, but a reused pid with a refused port does not', async t => {
  const { root, defer } = await workspace(t);
  let busy;
  const port = await tcp(defer, socket => { busy = socket; socket.resume(); });
  const owner = { url: `http://${host}:${port}`, pid: process.pid }, next = { ...owner, url: `http://${host}:0` };
  await claimHost(root, owner);
  await assert.rejects(claimHost(root, next), { code: 'already-running' });
  assert.equal(await readFile(join(root, 'host.json'), 'utf8'), JSON.stringify(owner));
  busy.server.close();
  busy.destroy();
  await (await claimHost(root, next))();
});

test('G1-03: gateway construction failure lets serve exit rather than holding HTTP open', async t => {
  const { root } = await workspace(t);
  await writeFile(join(root, 'gateway'), 'not a directory');
  await assert.rejects(exec(process.execPath, [cli, 'serve', '--data', root], { timeout: 4000, windowsHide: true }),
    failure => failure.code === 1 && !failure.killed && /gateway/.test(failure.stderr));
});

test('G1-11: a split UTF-8 character survives, oversized JSON is not acted on', async t => {
  const { root, defer } = await workspace(t);
  const service = await startAgentHost({ dataRoot: root, gateway: { listen } });
  defer(() => service.close());
  const gateway = service.gateway, handle = gateway.handle.bind(gateway);
  gateway.handle = (req, ...args) => handle({ method: req.method, async *[Symbol.asyncIterator]() {
    for await (const chunk of req) for (const byte of chunk) yield Buffer.of(byte);
  } }, ...args);
  const url = new URL(service.url);
  const rename = name => fetch(new URL('/dsh-go/v1/gateway', url), { method: 'POST',
    headers: { authorization: `Bearer ${url.searchParams.get('token')}` }, body: JSON.stringify({ action: 'rename', name }) });
  assert.equal((await (await rename('电脑')).json()).name, '电脑');
  assert.equal((await rename('中'.repeat(1400))).status, 400);
  assert.equal(gateway.name, '电脑');
});

// Use only a synthetic login item, even if the developer has the host installed.
async function installer(t, root) {
  if (process.platform === 'darwin') {
    const home = process.env.HOME;
    process.env.HOME = root;
    t.after(() => { process.env.HOME = home; });
  }
  const original = process.env.DSH_GO_HOST_HOME;
  process.env.DSH_GO_HOST_HOME = join(root, 'program');
  const service = await import(`../agent-host/lib/service/install.js?root=${encodeURIComponent(root)}`);
  if (original === undefined) delete process.env.DSH_GO_HOST_HOME; else process.env.DSH_GO_HOST_HOME = original;
  const login = { command: '', writes: 0 };
  t.mock.method(childProcess, 'execFile', (file, args, options, done) => {
    if (file !== 'reg') return done(new Error('not installed'), '', '');
    if (args[0] === 'add') { login.command = args.at(-1); login.writes++; }
    done(login.command ? null : new Error('missing'), `    dsh-go-agents    REG_SZ    ${login.command}\r\n`, '');
  });
  syncBuiltinESMExports();
  t.after(() => { t.mock.restoreAll(); syncBuiltinESMExports(); });
  return { ...service, login, update: id => service.install({ id, dataRoot: root }) };
}

test('G1-04/06: concurrent publishers copy once; missing entry and runner are repaired', async t => {
  const { root } = await workspace(t);
  const { PROGRAM_ROOT, RUNNER, update, readInstalled } = await installer(t, root);
  const cp = fs.cp;
  let copies = 0;
  t.mock.method(fs, 'cp', async (source, ...args) => {
    if (source.endsWith('bin')) { copies++; await delay(40); }
    return cp(source, ...args);
  });
  syncBuiltinESMExports();
  const results = await Promise.allSettled(['one', 'two', 'three'].map(update));
  assert.deepEqual(results.map(result => result.status), Array(3).fill('fulfilled'));
  const { current } = await readInstalled();
  const versions = join(PROGRAM_ROOT, 'versions'), bin = join(versions, current.hash, 'bin/dsh-go-agents.js');
  await mkdir(join(versions, '.staging'));
  await rm(join(PROGRAM_ROOT, 'state.json'));
  await update('reuse');
  assert.equal(copies, 1);
  await rm(bin);
  await update('repair');
  assert.deepEqual(await readFile(bin), await readFile(cli));
  const runner = await readFile(RUNNER);
  await utimes(RUNNER, 1, 1);
  await update('unchanged');
  assert.equal((await stat(RUNNER)).mtimeMs, 1000);
  await writeFile(RUNNER, 'incomplete');
  await update('repair runner');
  assert.deepEqual(await readFile(RUNNER), runner);
  await rm(RUNNER);
  await update('runner');
  assert.deepEqual(await readFile(RUNNER), runner);
  assert.deepEqual((await readdir(versions)).sort(), ['.staging', current.hash]);
});

test('G1-12: clean expired 13-hex uploads but not live uploads', async t => {
  const { root } = await workspace(t), { update } = await installer(t, root);
  const name = 'incoming-123456789abcd';
  await mkdir(join(root, name));
  await writeFile(join(root, name + '.tgz'), '');
  await mkdir(join(root, 'incoming-123456789abce'));
  for (const suffix of ['', '.tgz']) await utimes(join(root, name + suffix), 1, 1);
  await update('clean');
  assert.deepEqual((await readdir(root)).filter(n => n.startsWith('incoming-')), ['incoming-123456789abce']);
});

if (windows) test('G1-07: cold start refreshes stale login commands exactly once and respects off', async t => {
  const { root } = await workspace(t), { update, start, RUNNER, login } = await installer(t, root);
  await update('installed');
  t.mock.method(childProcess, 'spawn', () => { throw new Error('runner reached'); });
  syncBuiltinESMExports();
  const cold = () => assert.rejects(start(root), /runner reached/);
  await cold();
  assert.equal(login.writes, 0);
  login.command = `conhost.exe --headless "old node" "${RUNNER}"`;
  await cold(); await cold();
  assert.equal(login.command, `conhost.exe --headless "${process.execPath}" "${RUNNER}"`);
  assert.equal(login.writes, 1);
  login.command = `conhost.exe --headless "${process.execPath}" "old runner"`;
  await cold();
  assert.equal(login.writes, 2);
  login.command = `other ${login.command}`;
  await cold();
  assert.equal(login.writes, 3);
});

async function fakeDsh(t, script, name = '含 空格', startMs = 4000) {
  const { root, defer } = await workspace(t), bin = join(root, name);
  await mkdir(bin);
  await writeFile(join(bin, 'web.cjs'), script);
  if (windows) await writeFile(join(bin, 'dsh.cmd'), '@set "BIN=%~dp0"\r\n@node "%BIN%web.cjs" %*\r\n');
  else await writeFile(join(bin, 'dsh'), `#!/bin/sh\nexec "${process.execPath}" "${bin}/web.cjs" "$@"\n`, { mode: 0o755 });
  const dsh = createDsh({ dataRoot: root, home: root, env: { PATH: bin }, startMs });
  defer(() => dsh.stop());
  return { root, dsh };
}

const web = `
const s = require('node:http').createServer((req,res) => res.writeHead(303, {'set-cookie':'dsh-auth-local=test'}).end());
s.listen(0, '127.0.0.1', () => console.log('http://127.0.0.1:' + s.address().port + '/?token=test'));`;

test('G1-08: a fallback launcher under a Unicode path with spaces runs version and web', async t => {
  const { dsh } = await fakeDsh(t, `if (process.argv[2] === '--version') console.log('fixture'); else {${web}}`);
  assert.equal((await dsh.status()).version, 'fixture');
  assert.equal((await dsh.start()).running, true);
});

if (windows) test('G1-09: timeout reaps the cmd child before dropping web.pid', async t => {
  const { dsh, root } = await fakeDsh(t, `require('node:fs').writeFileSync('child.pid', String(process.pid)); setInterval(()=>{}, 1000);`, 'bin', 1200);
  await assert.rejects(dsh.start(), { code: 'start-failed' });
  const pid = Number(await readFile(join(root, 'child.pid')));
  try { assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' }); }
  finally { try { process.kill(pid); } catch { /* gone */ } }
  await assert.rejects(stat(join(root, 'dsh/web.pid')), { code: 'ENOENT' });
});

test('G1-10: a slow uncached --version does not hold up an already ready web', async t => {
  const { dsh } = await fakeDsh(t, `if (process.argv[2] === '--version') setTimeout(() => console.log('late'), 3500); else {${web}}`, 'bin');
  const started = await dsh.start();
  assert.equal(started.running, true);
  assert.equal(started.version, null);
  assert.equal((await dsh.status()).version, 'late');
});

test('G2-01: forgetting a neighbour drops backlog, not the cursor of the same boot', async t => {
  const a = new Node('A'), heard = [], b = new Node('B', { onMessage: (_, body) => heard.push(body) });
  const neighbours = new Neighbours({ node: a, rooms: { self: 'local', reachChanged() {} }, peers: { lost() {} } });
  t.after(() => neighbours.dispose());
  b.feed('hive').append({ here: { id: 'remote', name: 'desk' } });
  b.listen('A');
  function connect() {
    const left = a.link('B', frame => queueMicrotask(() => right.receive(frame)));
    const right = b.link('A', frame => queueMicrotask(() => left.receive(frame)));
    return () => { left.down(); right.down(); };
  }
  const cut = connect();
  a.send('B', 'one'); await tick();
  assert.deepEqual(heard, ['one']);
  t.mock.timers.enable({ apis: ['setTimeout'] });
  cut();
  a.send('B', 'backlog');
  t.mock.timers.tick(30 * 60_000);
  assert.equal(neighbours.nodeOf('remote'), undefined);
  connect(); a.send('B', 'new'); await tick();
  assert.deepEqual(heard, ['one', 'new']);
  assert.equal(a.feed('to/B').floor, 3);
});

test('G2-03: closing a reader frees the link for the waiting reader without another frame', async () => {
  const node = new Node('A'), sent = [], link = node.link('B', frame => sent.push(frame));
  node.feed('first').append('x'.repeat(20000));
  node.feed('second').append('next');
  link.receive(['open', 1, 'A/first']); link.receive(['open', 2, 'A/second']);
  await tick();
  const second = () => sent.filter(([op, ch]) => op === 'data' && ch === 2).flatMap(frame => frame[2]);
  assert.deepEqual(second(), []);
  link.receive(['close', 1]); await tick();
  assert.deepEqual(second(), [[1, 'next']]);
});

test('G2-13: a relay passes on final ACKs but retains data for the slowest reader', async () => {
  const relay = new Node('R'), sent = [], upstream = relay.link('A', frame => sent.push(frame));
  const down = relay.link('B', () => {}), name = 'A/to/B';
  for (const ch of [1, 2]) down.receive(['open', ch, name]);
  const { sub, feed } = relay.copies.get(name);
  upstream.receive(['data', sub.ch, [[1, 'first'], [2, 'second']], { head: 2, epoch: 'e', floor: 0 }]);
  await tick();
  down.receive(['ack', 1, 'e', 2]);
  assert.deepEqual(sent.at(-1), ['ack', sub.ch, 'e', 2]);
  assert.equal(feed.entries.size, 2);
  down.receive(['ack', 2, 'e', 1]);
  assert.deepEqual([...feed.entries.keys()], [2]);
  down.receive(['close', 2]);
  assert.equal(feed.entries.size, 0);
  upstream.receive(['data', sub.ch, [[3, 'third']]]);
  await tick(); down.receive(['ack', 1, 'e', 3]);
  assert.equal(feed.floor, 3);
  // The old watermark must not trim the new epoch between reset and the scheduled pump.
  down.receive(['open', 2, name, { epoch: 'e', after: 3, done: 3 }]);
  upstream.receive(['data', sub.ch, [[1, 'new']], { head: 1, epoch: 'new', floor: 0 }]);
  down.receive(['close', 2]);
  await tick();
  assert.deepEqual(feed.after(0), [[1, 'new']]);
});

function stalled(t, room) {
  const socket = new EventEmitter(), sent = [];
  socket.write = frame => { sent.push(frame[2]); return room; };
  socket.destroy = () => {};
  const wire = new Wire({ socket, session: { encrypt: data => data }, initiator: true, messages: {} });
  t.after(() => wire.close());
  return { wire, socket, sent, stream: wire.open('agents') };
}

for (const wake of [false, true]) test(`G2-06: RESET ${wake ? 'right after' : 'while awaiting'} drain cancels only that writer`, async t => {
  const { wire, socket, stream, sent } = stalled(t, false), other = wire.open('agents');
  let result, finished = false;
  stream.write(Buffer.alloc(WINDOW), failure => { result = failure; });
  other.write('ok', () => { finished = true; });
  if (wake) socket.emit('drain');
  stream.reset('cancelled'); await tick();
  assert(result instanceof Error);
  socket.emit('drain'); await tick();
  assert(finished);
  assert.equal(sent.filter(type => type === DATA).length, 2);
});

test('G2-12: each credit wake removes its close listener; a simultaneous RESET wins', async t => {
  const { stream, sent } = stalled(t, true);
  let result;
  stream.write(Buffer.alloc(WINDOW + 20), failure => { result = failure; });
  for (let i = 0; i < 16; i++) {
    stream.addCredit(1); await tick();
    assert(stream.listenerCount('close') <= 1);
  }
  const count = sent.length;
  stream.addCredit(4); stream.reset('cancelled'); await tick();
  assert(result instanceof Error);
  assert.equal(sent.length, count);
  assert.equal(stream.listenerCount('close'), 0);
});

function localGateway({ root, defer }, options = {}) {
  const gateway = new Gateway({ dataRoot: root, listen, token: () => 'fixture', node: () => new Node('host'), ...options });
  defer(() => gateway.close());
  return gateway;
}

async function phone(gateway, defer, options = {}) {
  const link = parseLink((await gateway.pair()).pairing.link);
  const { wire } = await dialGateway({ addresses: link.addresses, identity: generateKey(), hostKey: gateway.key.publicKey,
    hello: { pair: link.secret }, ...options });
  defer(() => wire.close());
  return wire;
}

test('G2-02: local EOF while the peer withholds credit delivers the last byte and END', { timeout: 8000 }, async t => {
  const work = await workspace(t), { defer } = work, body = Buffer.alloc(WINDOW + 1, 42);
  const port = await tcp(defer, socket => socket.end(body));
  const gateway = localGateway(work, { target: () => ({ host, port }) });
  const wire = await phone(gateway, defer);
  const connect = net.connect, closed = Promise.withResolvers();
  t.mock.method(net, 'connect', options => {
    const socket = connect(options);
    socket.once('close', closed.resolve);
    return socket;
  });
  const stream = wire.open('agents');
  await closed.promise;
  const chunks = [];
  for await (const chunk of stream) chunks.push(chunk);
  assert.equal(stream.resetReason, undefined);
  assert(Buffer.concat(chunks).equals(body));
});

test('G2-11: a cancelled DSH lookup cannot open a local socket', async t => {
  const work = await workspace(t), first = Promise.withResolvers(), barrier = Promise.withResolvers();
  let calls = 0;
  const gateway = localGateway(work, { dsh: { async endpoint() {
    if (++calls === 1) return first.promise;
    barrier.resolve();
  } } });
  const wire = await phone(gateway, work.defer);
  const connect = t.mock.method(net, 'connect', () => new net.Socket());
  wire.open('dsh').destroy();
  wire.open('dsh');
  await barrier.promise;
  first.resolve({ port: 1 }); await tick();
  assert.equal(connect.mock.callCount(), 0);
});

test('G2-04: every address gets a full handshake; explicit refusals stop the search', async t => {
  const work = await workspace(t), { defer } = work;
  const gateway = localGateway(work), { addresses } = await gateway.pair();
  let hits = 0;
  const wrong = await tcp(defer, socket => { hits++; socket.on('error', () => {}); socket.end('not a gateway'); });
  const slow = await tcp(defer, socket => socket.resume());
  const candidates = [`${host}:${wrong}`, `${host}:${slow}`, ...addresses];
  const wire = await phone(gateway, defer, { addresses: candidates, handshakeMs: 300 });
  assert(!wire.closed);
  for (const [code, hello] of [['unknown', {}], ['expired', { pair: 'invalid' }], ['version', { v: 2 }]]) {
    await assert.rejects(dialGateway({ identity: generateKey(), hostKey: gateway.key.publicKey,
      addresses: [...addresses, candidates[0]], hello }), { code });
  }
  assert.equal(hits, 1);
});

test('G2-05: failed handshakes rediscover; UDP bind failure releases redial for a later attempt', async t => {
  const work = await workspace(t), { root, defer } = work;
  const bad = await tcp(defer, socket => socket.destroy());
  await mkdir(join(root, 'gateway'));
  const publicKey = generateKey().publicKey.toString('base64url');
  await writeFile(join(root, 'gateway/devices.json'), JSON.stringify([{ id: 'peer', dial: true, publicKey, addresses: [`${host}:${bad}`] }]));
  let attempts = 0, closes = 0;
  t.mock.method(dgram, 'createSocket', () => {
    const socket = new EventEmitter();
    socket.bind = () => {
      // First bind never calls back. The second fails before a listening socket exists.
      if (++attempts > 1) queueMicrotask(() => socket.emit('error', new Error('bind failed')));
    };
    socket.close = () => {
      if (++closes === 2) throw Object.assign(new Error('not running'), { code: 'ERR_SOCKET_DGRAM_NOT_RUNNING' });
    };
    return socket;
  });
  localGateway(work, { backoff: { min: 10, max: 20 }, discovery: { targets: [host] } });
  await until(() => attempts >= 3);
  assert.equal(closes, attempts);
});

test('G2-09/10: rediscover after listener bind failure; a live pairing follows current interfaces', async t => {
  const work = await workspace(t);
  let binds = 0;
  t.mock.method(dgram, 'createSocket', () => {
    const socket = new EventEmitter();
    socket.bind = port => { assert.equal(port, 47115); if (++binds === 1) socket.emit('error', new Error('busy')); };
    socket.close = () => { if (binds === 1) throw Object.assign(new Error('not running'), { code: 'ERR_SOCKET_DGRAM_NOT_RUNNING' }); };
    return socket;
  });
  const gateway = localGateway(work, { listen: { host } });
  const before = (await gateway.pair()).pairing;
  gateway.addresses = () => ['192.0.2.2:9090'];
  const after = gateway.state().pairing;
  await gateway.pair();
  assert.equal(binds, 2);
  assert.deepEqual(parseLink(after.link), { ...parseLink(before.link), addresses: gateway.addresses() });
  assert.equal(after.expires, before.expires);
  t.mock.method(Date, 'now', () => after.expires);
  assert.equal(gateway.state().pairing, null);
});

if (windows) test('G2-07: only a missing application filter counts as missing, not a service or rule query failure', async () => {
  async function query(filter, rule = '') {
    const script = `function Get-NetFirewallApplicationFilter { ${filter} }
      function Get-NetFirewallRule { ${rule} }
      ${FIREWALL_QUERY_SCRIPT}`;
    try {
      const { stdout } = await exec('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', script],
        { env: { ...process.env, DSH_GO_PROGRAM: 'C:\\fixture.exe' }, windowsHide: true });
      return parseFirewallState(stdout);
    } catch (failure) { assert.equal(failure.code, 1); return parseFirewallState('', failure); }
  }
  assert.equal(await query("Write-Error -ErrorId CmdletizationQuery_NotFound_AppPath -Category ObjectNotFound 'absent'"), 'missing');
  assert.equal(await query("Write-Error -Category PermissionDenied 'denied'"), null);
  assert.equal(await query("'filter'", "Write-Error 'service unavailable'"), null);
});

test('host and bridge share the same neighbour, node and feed bytes', async () => {
  for (const name of ['agents/neighbours.js', 'hive/node.js', 'hive/feed.js']) {
    const bytes = path => readFile(new URL(`../${path}/lib/${name}`, import.meta.url));
    assert((await bytes('agent-host')).equals(await bytes('bridge/dsh-go-bridge')), name);
  }
});
