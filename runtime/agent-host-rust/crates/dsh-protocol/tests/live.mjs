import assert from 'node:assert/strict';
import { once } from 'node:events';
import net from 'node:net';
import { createInterface } from 'node:readline';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { registerHooks } from 'node:module';
import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
const [lib, root, mode, source] = process.argv.slice(2);
// Test the original v2.1.0 modules without replacing the working tree.
if (source === 'baseline') {
  const commit = '605d8742fd3441e8242e39ae1f65b8e4abe0f572';
  const prefix = new URL('../', pathToFileURL(join(lib, 'gateway/gateway.js'))).href;
  const cwd = fileURLToPath(new URL('../../../', prefix));
  const loaded = new Set();
  registerHooks({ load(url, context, next) {
    if (!url.startsWith(prefix)) return next(url, context);
    const name = url.slice(prefix.length);
    const bytes = execFileSync('git', ['show', `${commit}:runtime/agent-host/lib/${name}`], { cwd, windowsHide: true });
    loaded.add(name);
    return {format:'module', source:bytes, shortCircuit:true};
  }});
  process.on('exit', () => {
    for (const name of ['gateway/gateway.js','gateway/noise.js','gateway/wire.js','hive/node.js','hive/room.js']) assert(loaded.has(name), name);
  });
}
const load = name => import(pathToFileURL(join(lib, name)));
const { Gateway, dialGateway, parseLink } = await load('gateway/gateway.js');
const { generateKey } = await load('gateway/noise.js');
const { Wire } = await load('gateway/wire.js');
const { Node } = await load('hive/node.js');
const { RoomLog } = await load('hive/room.js');
const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const node = new Node('js');
const room = new RoomLog('js');
const entries = [
  { id: '1.js', at: [1, 'js'], time: 1, by: 'js', open: { title: '联调😀' } },
  { id: '2.js', at: [2, 'js'], time: 2, by: 'js', add: { id: 'task', title: 'build' } },
  { id: '😀', at: [3, 'js'], time: 3, by: 'js', task: 'task', on: '2.js', change: { state: 'done', result: 'JS' } },
];
for (const r of entries) { room.know(r); node.feed('t/room').append(r); }
let synced;
const done = new Promise(resolve => { synced = resolve; });
node.subscribe('rust/t/room', {}, list => {
  for (const [, r] of list) room.know(r);
  if (room.records.size === 5) synced();
});
const length = 600 * 1024 + 17;
const host = '127.0.0.1';
let gw, server, wire;
const timer = setTimeout(() => { throw Error('interop timeout'); }, 30000);
if (mode === 'host') {
  server = net.createServer({allowHalfOpen: true}, sock => sock.pipe(sock));
  server.listen(0, host); await once(server, 'listening');
  gw = new Gateway({dataRoot:root, name:'Node 测试', version:'1', token:()=> 'synthetic', node:()=>node,
    target:()=>({host,port:server.address().port}), listen:{host,discoveryPort:null}});
  console.log((await gw.pair()).pairing.link);
  await done;
} else {
  const p = parseLink((await lines.next()).value);
  const result = await dialGateway({addresses:p.addresses, hostKey:Buffer.from(p.publicKey,'base64url'),
    identity:generateKey(),hello:{name:'Node',platform:process.platform,kind:'computer',pair:p.secret}});
  wire = result.wire; assert(wire instanceof Wire); assert.equal(result.reply.platform,process.platform);
  assert.equal(result.reply.token,'synthetic');
  const agents = [1,2,3].map(async seed=>{
    const s=wire.open('agents'); const data=Buffer.alloc(length);
    for(let i=0;i<length;i++) data[i]=(i*31+seed)&255;
    s.end(data); const chunks=[]; for await(const chunk of s) chunks.push(chunk);
    assert(Buffer.concat(chunks).equals(data), 'echo mismatch');
  });
  const hive=wire.open('hive'); const write=f=>hive.write(JSON.stringify(f)+'\n'); write({node:node.id});
  let link; createInterface({input:hive}).on('line',line=>{
    const f=JSON.parse(line); if (!link) link=node.link(f.node,write); else link.receive(f);
  });
  await Promise.all([...agents,done]);
}
console.log(JSON.stringify({records:room.all(),board:[...room.board().values()]}));
await lines.next(); clearTimeout(timer); wire?.close(); gw?.close(); server?.close(); process.exit(0);
