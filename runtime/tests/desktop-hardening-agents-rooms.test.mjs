import assert from 'node:assert/strict';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

const mirrors = ['agent-host', 'bridge/dsh-go-bridge'].map(path => new URL(`../${path}/lib/`, import.meta.url));

test('desktop Rooms mirrors match byte for byte', async () => {
  const [host, bridge] = await Promise.all(mirrors.map(base => readFile(new URL('agents/rooms.js', base))));
  assert.ok(host.equals(bridge));
});

for (const base of mirrors) {
  test(`${base.pathname.split('/').at(-3)}: history pages all 502 out-of-order committed chats after trimming, ignoring a dangling transaction`, async t => {
    const { Rooms } = await import(new URL('agents/rooms.js', base));
    const { Node } = await import(new URL('hive/node.js', base));
    const { Peers } = await import(new URL('agents/peers.js', base));
    const dataRoot = await mkdtemp(join(tmpdir(), 'dsh-room-pages-'));
    await mkdir(join(dataRoot, 'hive'));
    const row = (n, body) => ({ room: 'test', record: { id: `m${n}`, at: [n, 'writer'], by: 'a', time: Date.now(), ...body } });
    const chats = Array.from({ length: 502 }, (_, i) => row(i + 2, { say: `chat ${i}`, to: [] }));
    const journal = [
      row(0, { open: { title: 'history' } }),
      row(1, { seat: { id: 'a', agent: 'a', node: 'writer', label: 'A' } }),
      ...chats.slice(2).reverse(),
      { ...chats[1], tx: 'saved' },
      { ...row(1.5, { say: 'not committed', to: [] }), tx: 'lost' },
      { ...chats[0], tx: 'saved' },
      { commit: 'saved' },
    ];
    await writeFile(join(dataRoot, 'hive', 'rooms.jsonl'), journal.map(entry => JSON.stringify(entry)).join('\n') + '\n');
    const node = new Node('local'), rooms = new Rooms({ node, peers: new Peers([]), dataRoot });
    t.after(async () => { await rooms.dispose(); await rm(dataRoot, { recursive: true }); });
    await rooms.ready;
    assert.equal([...node.feed('t/test').entries.values()].filter(([, record]) => record.say).length, 500);
    const seen = [];
    let before;
    for (;;) {
      const page = await rooms.read('room/test/a', 'room/test', { count: 50, before });
      if (page === 'Nothing before that.') break;
      const messages = page.split('\n\n');
      seen.unshift(...messages);
      before = messages[0].split(' ')[0].slice(1);
      assert.ok(seen.length <= 502);
    }
    assert.equal(seen.length, 502);
    assert.deepEqual(seen, chats.map(({ record }) => `#${record.id} a: ${record.say}`));
  });
}
