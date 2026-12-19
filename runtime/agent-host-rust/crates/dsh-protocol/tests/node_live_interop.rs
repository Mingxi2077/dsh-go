use dsh_protocol::{
    gateway::GatewayManager,
    hive::{Event, HiveBatch, HiveLink, HiveNode},
    room_log::{Room, RoomLog},
    wire::WireStream,
};
use dsh_types::{HiveHostId, HiveNodeId};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    task::JoinSet,
    time::timeout,
};
const N: usize = 600 * 1024 + 17;
struct Node(Child);
impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
async fn sync(stream: WireStream, batched: bool) -> Value {
    let mut n = HiveNode::new(HiveNodeId("rust".into()));
    let mut room = Room::new(HiveHostId("rust".into()));
    for r in [
        json!({"id":"\u{e000}","at":[3,"rust"],"time":3,"by":"rust","task":"task","on":"2.js","change":{"state":"done","result":"Rust"}}),
        json!({"id":"4.rust","at":[4,"rust"],"time":4,"by":"rust","say":"收到✅","to":[]}),
    ] {
        room.know(serde_json::from_value(r.clone()).unwrap());
        n.put("t/room", r, Value::Null, 10);
    }
    let mut link = HiveLink::connect(stream, &n.id).await.unwrap();
    assert_eq!(link.peer, "js");
    n.subscribe("js/t/room", Default::default());
    n.link(&link.peer);
    let mut sent = false;
    let mut batch = HiveBatch::default();
    loop {
        let events = if batched {
            let events = n.drain_jsonl(&mut batch);
            for frame in
                serde_json::Deserializer::from_slice(batch.bytes(&link.peer)).into_iter::<Value>()
            {
                let f = frame.unwrap();
                sent |= f[0] == "data" && f[2].as_array().is_some_and(|a| a.len() == 2);
            }
            link.write_batch(&batch).await.unwrap();
            events
        } else {
            n.drain()
        };
        for event in events {
            match event {
                Event::Frame(peer, f) => {
                    assert_eq!(peer, link.peer);
                    sent |= f[0] == "data" && f[2].as_array().is_some_and(|a| a.len() == 2);
                    link.write(&f).await.unwrap();
                }
                Event::Entries { entries, .. } => {
                    for e in entries {
                        room.know(serde_json::from_value(e[1].clone()).unwrap());
                    }
                }
                _ => panic!("unexpected hive event"),
            }
        }
        if sent && room.all().len() == 5 && n.flight("js").unwrap().0 == 0 {
            break;
        }
        link.receive(&mut n).await.unwrap();
    }
    assert_eq!(room.board()[0]["result"], "JS");
    assert_eq!(room.board()[0]["others"][0]["result"], "Rust");
    json!({"records":room.all(),"board":room.board()})
}
async fn agents(mut stream: WireStream, seed: usize, dial: bool, baseline: bool) {
    assert_eq!(stream.service, "agents");
    let data: Vec<_> = (0..N).map(|i| (i * 31 + seed) as u8).collect();
    let mut got = vec![];
    if dial {
        let (mut r, mut w) = tokio::io::split(stream);
        // Before G2-02 the JS TCP tunnel destroyed pending echo writes on local
        // EOF. Exercise full duplex there; the hardened host also gets early END.
        if baseline {
            got.resize(N, 0);
            tokio::try_join!(w.write_all(&data), r.read_exact(&mut got)).unwrap();
            w.shutdown().await.unwrap();
            r.read_to_end(&mut got).await.unwrap();
        } else {
            tokio::try_join!(
                async {
                    w.write_all(&data).await?;
                    w.shutdown().await
                },
                r.read_to_end(&mut got)
            )
            .unwrap();
        }
    } else {
        stream.read_to_end(&mut got).await.unwrap();
        stream.write_all(&got).await.unwrap();
        stream.shutdown().await.unwrap();
    }
    assert!(got == data, "stream {seed}: got {} bytes", got.len());
}
async fn run(dial: bool, source: &str) {
    let root = tempfile::tempdir().unwrap();
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib = base.join("../../../agent-host/lib").canonicalize().unwrap();
    let host = GatewayManager::load(
        &root.path().join("rust"),
        "Rust 蜂".into(),
        "1".into(),
        "synthetic".into(),
    )
    .unwrap();
    let mut server = host
        .listen("127.0.0.1:0".parse().unwrap(), None)
        .await
        .unwrap();
    let mut node = Node(
        Command::new("node")
            .arg(base.join("tests/live.mjs"))
            .arg(lib)
            .arg(root.path())
            .arg(if dial { "host" } else { "client" })
            .arg(source)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = node.0.stdin.take().unwrap();
    let mut output = BufReader::new(node.0.stdout.take().unwrap()).lines();
    let (conn, addr) = if dial {
        let uri = output.next().unwrap().unwrap();
        let addr = dsh_protocol::pair::Link::parse(&uri).unwrap().addresses[0].clone();
        let (conn, reply) = host.join(&uri).await.unwrap();
        assert_eq!(reply["token"], "synthetic");
        (conn, addr)
    } else {
        writeln!(input, "{}", host.pair(server.bound).unwrap().0).unwrap();
        (server.accept().await.unwrap(), server.bound.to_string())
    };
    assert_eq!(conn.dialed, dial);
    assert_eq!(host.devices().len(), 1);
    let mut jobs = JoinSet::new();
    for i in 1..=3 {
        let s = if dial {
            conn.wire.open("agents").unwrap()
        } else {
            conn.wire.accept().await.unwrap()
        };
        assert_eq!(s.id, 2 * i - 1);
        jobs.spawn(agents(s, i as usize, dial, source == "baseline"));
    }
    let hive = if dial {
        conn.wire.open("hive").unwrap()
    } else {
        conn.wire.accept().await.unwrap()
    };
    let view = sync(hive, source != "baseline").await;
    while let Some(result) = jobs.join_next().await {
        result.unwrap()
    }
    let actual: Value = serde_json::from_str(&output.next().unwrap().unwrap()).unwrap();
    assert_eq!(view, actual);
    writeln!(input, "stop").unwrap();
    assert!(node.0.wait().unwrap().success());
    if dial {
        let saved = GatewayManager::load(
            &root.path().join("gateway"),
            "Node".into(),
            "1".into(),
            "synthetic".into(),
        )
        .unwrap();
        assert_eq!(saved.identity().id(), conn.id);
        assert_eq!(saved.devices()[0].id, host.identity().id());
    }
    println!(
        "{source} {} @ {addr}: Noise IK authenticated; agents ids 1,3,5 x {N} bytes each way, exact; Hive 5 records and board identical",
        if dial {
            "Rust -> JS Gateway"
        } else {
            "JS -> Rust Gateway"
        }
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn js_to_rust() {
    timeout(Duration::from_secs(40), run(false, "workspace"))
        .await
        .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn rust_to_js() {
    timeout(Duration::from_secs(40), run(true, "workspace"))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn baseline_js_to_rust() {
    timeout(Duration::from_secs(40), run(false, "baseline"))
        .await
        .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn rust_to_baseline_js() {
    timeout(Duration::from_secs(40), run(true, "baseline"))
        .await
        .unwrap()
}
