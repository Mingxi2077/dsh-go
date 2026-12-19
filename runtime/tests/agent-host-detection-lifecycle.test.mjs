// Detection belongs to the hub until the vendor Promise settles, even after a timeout.
import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { syncBuiltinESMExports } from 'node:module';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import * as vendor from '../agent-host/lib/vendor/agent-backends/agent-backends.mjs';
import { AgentHub as HostHub } from '../agent-host/lib/agents/hub.js';
import { AgentHub as BridgeHub } from '../bridge/dsh-go-bridge/lib/agents/hub.js';

const tick = () => new Promise(resolve => setImmediate(resolve));

function fixture(t, Hub, hooks = {}) {
  const root = mkdtempSync(join(tmpdir(), 'agent-detection-lifecycle-'));
  const calls = [];
  const backend = id => ({
    id, descriptor: { label: id },
    detect(host) {
      calls.push(id);
      return id === 'codex' && hooks.detect ? hooks.detect(host) : Promise.resolve({ installed: true });
    },
  });
  const module = { ...vendor, locateExecutable: undefined, claudeBackend: backend('claude'), codexBackend: backend('codex'), ACP_PRESETS: [] };
  const hub = new Hub({ dataRoot: root, cliEnv: hooks.cliEnv, load: async () => { await hooks.load?.(); return module; } });
  t.after(async () => {
    hooks.release?.();
    await hub.dispose();
    rmSync(root, { recursive: true, force: true });
  });
  return { hub, calls, root };
}

for (const [name, Hub] of [['host', HostHub], ['bridge', BridgeHub]]) {
  test(`${name} channels drops a cached miss after install and a cached hit after removal and refresh`, async t => {
    const { hub, root } = fixture(t, Hub, { detect: async () => ({ installed: existsSync(cli) }) });
    const cli = join(root, process.platform === 'win32' ? 'codex.exe' : 'codex');
    const saved = { PATH: process.env.PATH, DSH_GO_NO_HOST_ENV_PROBE: process.env.DSH_GO_NO_HOST_ENV_PROBE };
    Object.assign(process.env, { PATH: root, DSH_GO_NO_HOST_ENV_PROBE: '1' });
    writeFileSync(join(root, 'npm'), '', { mode: 0o755 });
    // Run the real install lifecycle, substituting only the npm subprocess.
    const spawn = childProcess.spawn;
    const npm = t.mock.method(childProcess, 'spawn', (_file, args) => {
      if (args.includes('install')) writeFileSync(cli, '', { mode: 0o755 });
      return spawn(process.execPath, ['-e', ''], { windowsHide: true });
    });
    syncBuiltinESMExports();
    t.after(() => {
      npm.mock.restore();
      syncBuiltinESMExports();
      for (const [key, value] of Object.entries(saved)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
    });
    const installed = async () => (await hub.channels()).targets.find(row => row.backend === 'codex').installed;
    assert.equal(await installed(), false);
    assert.deepEqual(await hub.install('codex'), { ok: true });
    assert.equal(await installed(), true);
    rmSync(cli);
    await hub.list({ only: ['codex'], refresh: true });
    assert.equal(await installed(), false);
  });

  test(`${name} a late environment resolution cannot overwrite a newer refresh`, async t => {
    const entered = Promise.withResolvers(), release = Promise.withResolvers();
    const current = { PATH: 'new' };
    let resolves = 0;
    const { hub, calls } = fixture(t, Hub, {
      cliEnv: {
        lastResolvedAt: 0,
        invalidate() {},
        cachedDelta: () => current,
        cachedEnv: () => current,
        async resolve() {
          if (++resolves > 1) return { env: current };
          entered.resolve();
          return release.promise;
        },
      },
      detect: async host => ({ installed: host.env.PATH === 'new' }),
    });
    const list = async refresh => (await hub.list({ only: ['codex'], refresh })).find(row => row.id === 'codex');
    const installed = async () => (await hub.channels()).targets.find(row => row.backend === 'codex').installed;
    const older = list(true);
    await entered.promise;
    assert.equal((await list(true)).installed, true);
    assert.equal(await installed(), true);
    release.resolve({ env: { PATH: 'old' } });
    await older;
    assert.equal(await installed(), true);
    assert.equal((await list(false)).installed, true);
    assert.deepEqual(calls, ['codex'], 'the stale environment must not start a probe');
  });

  test(`${name} a late full scan cannot replace channels results for a new PATH`, async t => {
    const entered = Promise.withResolvers(), release = Promise.withResolvers();
    const { hub, root } = fixture(t, Hub, {
      detect: () => { entered.resolve(); return release.promise; },
      release: () => release.resolve({ installed: true }),
    });
    const oldPath = process.env.PATH;
    t.after(() => { process.env.PATH = oldPath; });
    const listing = hub.list({ only: ['codex'] });
    await entered.promise;
    process.env.PATH = root;
    const installed = async () => (await hub.channels()).targets.find(row => row.backend === 'codex').installed;
    assert.equal(await installed(), false);
    release.resolve({ installed: true });
    await listing;
    assert.equal(await installed(), false);
  });

  test(`${name} dispose waits for raw detection after the list timeout result`, async t => {
    const entered = Promise.withResolvers(), release = Promise.withResolvers();
    const { hub } = fixture(t, Hub, {
      detect: () => { entered.resolve(); return release.promise; },
      release: () => release.resolve({ installed: true }),
    });
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const listing = hub.list();
    await entered.promise;
    await tick();
    t.mock.timers.runAll();
    const rows = await listing;
    assert.equal(rows.find(row => row.id === 'codex').hint, 'detection timed out');
    let settled = false;
    const stopping = hub.dispose().then(() => { settled = true; });
    await tick();
    const stoppedBeforeVendor = settled;
    release.resolve({ installed: true });
    await stopping;
    assert.equal(stoppedBeforeVendor, false, 'a timeout result does not finish the vendor detection');
  });

  test(`${name} a list waiting for its module cannot start detection after disposal`, async t => {
    const entered = Promise.withResolvers(), release = Promise.withResolvers();
    const { hub, calls } = fixture(t, Hub, {
      load: () => { entered.resolve(); return release.promise; },
      release: () => release.resolve(),
    });
    const listing = hub.list().then(rows => ({ rows }), error => ({ error }));
    await entered.promise;
    const stopping = hub.dispose();
    release.resolve();
    const result = await listing;
    await stopping;
    assert.deepEqual(calls, [], 'shutdown must not launch detections when module loading completes');
    assert.equal(result.error?.code, 'disposed');
  });

  test(`${name} concurrent non-refresh lists coalesce in-flight detection for the same context`, async t => {
    const entered = Promise.withResolvers(), release = Promise.withResolvers();
    let codexCalls = 0;
    const { hub } = fixture(t, Hub, {
      detect: () => {
        codexCalls++;
        entered.resolve();
        return release.promise;
      },
      release: () => release.resolve({ installed: true, version: '1.0.0' }),
    });
    const first = hub.list({ cwd: '/work', locale: 'zh', only: ['codex'] });
    await entered.promise;
    const second = hub.list({ cwd: '/work', locale: 'zh', only: ['codex'] });
    await tick();
    assert.equal(codexCalls, 1, 'concurrent callers with identical context should share one detect call');
    release.resolve({ installed: true, version: '1.0.0' });
    const [a, b] = await Promise.all([first, second]);
    assert.equal(a.find(row => row.id === 'codex').version, '1.0.0');
    assert.equal(b.find(row => row.id === 'codex').version, '1.0.0');
  });

  test(`${name} refresh starts a fresh detection and prevents a slower stale probe from overwriting cache`, async t => {
    const firstEntered = Promise.withResolvers();
    const firstRelease = Promise.withResolvers();
    const secondRelease = Promise.withResolvers();
    let codexCalls = 0;
    const { hub } = fixture(t, Hub, {
      detect: () => {
        codexCalls++;
        if (codexCalls === 1) {
          firstEntered.resolve();
          return firstRelease.promise;
        }
        return secondRelease.promise;
      },
      release: () => {
        firstRelease.resolve({ installed: false });
        secondRelease.resolve({ installed: true, version: '2.0.0' });
      },
    });
    const first = hub.list({ cwd: '/work', locale: 'zh', only: ['codex'] });
    await firstEntered.promise;
    const refreshed = hub.list({ cwd: '/work', locale: 'zh', only: ['codex'], refresh: true });
    await tick();
    assert.equal(codexCalls, 2, 'explicit refresh must not reuse an older in-flight detection');
    secondRelease.resolve({ installed: true, version: '2.0.0' });
    const freshRows = await refreshed;
    assert.equal(freshRows.find(row => row.id === 'codex').version, '2.0.0');
    // Stale first probe finishes later and must not clobber the newer cached detection.
    firstRelease.resolve({ installed: false });
    await first;
    const cachedRows = await hub.list({ cwd: '/work', locale: 'zh', only: ['codex'] });
    assert.equal(codexCalls, 2);
    assert.equal(cachedRows.find(row => row.id === 'codex').installed, true);
    assert.equal(cachedRows.find(row => row.id === 'codex').version, '2.0.0');
  });
}
