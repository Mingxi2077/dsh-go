use dsh_protocol::{
    gateway::GatewayManager,
    hive::{Event, Feed, HiveBatch, HiveLink, HiveNode, size_of},
    wire::WINDOW,
};
use dsh_types::HiveNodeId;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{Duration, timeout},
};

fn node() -> HiveNode {
    let mut n =
        HiveNode::with_sources(HiveNodeId("A".into()), vec![], || 1, || "e".into(), || 0).unwrap();
    n.link("B");
    n.drain();
    n
}
#[test]
fn encoded_budget_matches_json_utf16() {
    for text in ["ascii", "汉字", "😀", "\n\"\u{1f}\\", "中文😀\t\r"] {
        let value = json!([1, text]);
        let expected = value.to_string().encode_utf16().count();
        let mut feed = Feed::new("e".into(), 2);
        feed.append(json!(text), Value::Null);
        feed.append(json!("tail"), Value::Null);
        assert_eq!(size_of(&value), expected);
        assert_eq!(feed.after(0, expected), (vec![value], expected));
    }
}
fn lines(n: &mut HiveNode, batch: &mut HiveBatch, peer: &str) -> Vec<Value> {
    assert!(n.drain_jsonl(batch).is_empty());
    let bytes = batch.bytes(peer);
    if !bytes.is_empty() {
        assert_eq!(bytes.last(), Some(&b'\n'));
    }
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|s| {
            let v: Value = serde_json::from_str(s).unwrap();
            assert_eq!(s, v.to_string());
            v
        })
        .collect()
}
#[test]
fn exact_chunk_and_message_credit_resume_after_ack() {
    let mut n = node();
    let mut batch = HiveBatch::default();
    for _ in 0..5 {
        n.put("to/B", json!("😀".repeat((16384 - 6) / 2)), Value::Null, 10);
    }
    n.receive("B", json!(["open", 1, "A/to/B"])).unwrap();
    let frames = lines(&mut n, &mut batch, "B");
    assert_eq!(frames.len(), 4);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f[2].as_array().unwrap().len(), 1);
        assert_eq!(f[2][0][0], i + 1);
    }
    assert!(lines(&mut n, &mut batch, "B").is_empty());
    n.receive("B", json!(["ack", 1, "e", 1])).unwrap();
    let frames = lines(&mut n, &mut batch, "B");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0][2][0][0], 5);
}
#[test]
fn encoded_relay_matches_values_with_tombstones_and_seats() {
    let mut a = node();
    let mut r = HiveNode::new(HiveNodeId("B".into()));
    r.link("A");
    r.link("C");
    r.drain();
    a.own("t/room", 10);
    let mut c = HiveNode::new(HiveNodeId("C".into()));
    c.link("B");
    c.receive("B", json!(["node", "B", 1, ["A", "C"], "b"]))
        .unwrap();
    c.drain();
    c.subscribe("A/t/room", Default::default());
    c.receive("B", json!(["node", "A", 1, ["B"], "e"])).unwrap();
    let mut batch = HiveBatch::default();
    for f in lines(&mut c, &mut batch, "B") {
        r.receive("C", f).unwrap();
    }
    for f in lines(&mut r, &mut batch, "A") {
        a.receive("B", f).unwrap();
    }
    let ops = [
        json!({"seat":{"id":"汉😀","agent":"x"}}),
        json!({"seatMode":{"seat":"汉😀","mode":"ask"}}),
        json!({"seatRemove":"汉😀"}),
    ];
    for (i, v) in ops.iter().enumerate() {
        a.put("t/room", v.clone(), json!({"k":i}), 10);
    }
    a.put("t/room", json!({"say":"\n\"\u{1f}"}), json!({"x":1}), 10);
    let expected = json!([[1,ops[0],{"k":0}],[3,ops[2],{"k":2}],[4,{"say":"\n\"\u{1f}"},{"x":1}]]);
    for f in lines(&mut a, &mut batch, "B") {
        r.receive("A", f).unwrap();
    }
    let frames = lines(&mut r, &mut batch, "C");
    assert_eq!(
        frames,
        vec![json!(["data",1,expected,{"head":4,"epoch":"e","floor":0}])]
    );
    assert_eq!(batch.bytes("A"), b"[\"ack\",1,\"e\",4]\n");
    c.receive("B", frames.into_iter().next().unwrap()).unwrap();
    assert!(
        matches!(&c.drain()[0],Event::Entries{entries,..} if entries==expected.as_array().unwrap())
    );
}
#[tokio::test]
async fn peer_batch_matches_serde_and_writes_once_per_round() {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };
    #[derive(Default)]
    struct Sink(Vec<Vec<u8>>);
    impl tokio::io::AsyncWrite for Sink {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            b: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.push(b.to_vec());
            Poll::Ready(Ok(b.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("unexpected flush")
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("unexpected shutdown")
        }
    }
    let mut reference = node();
    let mut actual = node();
    let mut sink = Sink::default();
    let mut batch = HiveBatch::default();
    for round in 0..2 {
        for n in [&mut reference, &mut actual] {
            if round == 0 {
                n.receive("B", json!(["open", 4, "A/to/B"])).unwrap();
            } else {
                n.receive("B", json!(["open", 5, "A/private"])).unwrap();
                for _ in 0..3 {
                    n.send("B", json!({"nested":["\"\n😀",1.25,"汉".repeat(16384)]}));
                }
            }
        }
        let mut expected = vec![];
        for event in reference.drain() {
            let Event::Frame(peer, f) = event else {
                panic!("unexpected local event")
            };
            assert_eq!(peer, "B");
            serde_json::to_writer(&mut expected, &f).unwrap();
            expected.push(b'\n');
        }
        assert_eq!(
            expected.iter().filter(|b| **b == b'\n').count(),
            [1, 4][round]
        );
        assert!(actual.drain_jsonl(&mut batch).is_empty());
        batch.write_to("B", &mut sink).await.unwrap();
        assert_eq!(sink.0.len(), round + 1);
        assert_eq!(sink.0[round], expected);
    }
}
fn large_batch() -> HiveBatch {
    let mut n = node();
    let mut batch = HiveBatch::default();
    for i in 1..=3 {
        n.put("to/B", json!("z".repeat(16384)), Value::Null, 10);
        assert_eq!(n.feed("A/to/B").unwrap().head, i);
    }
    n.put("to/B", json!("大".repeat(WINDOW)), Value::Null, 10);
    n.receive("B", json!(["open", 1, "A/to/B"])).unwrap();
    assert!(n.drain_jsonl(&mut batch).is_empty());
    batch
}
#[tokio::test]
async fn tcp_batch_crosses_reader_boundaries() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, server) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let mut tx = client.unwrap();
    let mut rx = BufReader::with_capacity(127, server.unwrap().0).lines();
    let batch = large_batch();
    timeout(Duration::from_secs(5), async {
        tokio::join!(
            async { batch.write_to("B", &mut tx).await.unwrap() },
            async {
                for i in 1..=4 {
                    let line = rx.next_line().await.unwrap().unwrap();
                    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()[2][0][0], i);
                }
            }
        );
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn wire_batch_resumes_after_slow_reader_exhausts_credit() {
    let root = tempfile::tempdir().unwrap();
    let host = |name: &str| {
        GatewayManager::load(
            &root.path().join(name),
            name.into(),
            "1".into(),
            "synthetic".into(),
        )
        .unwrap()
    };
    let a = host("a");
    let b = host("b");
    let mut server = b
        .listen("127.0.0.1:0".parse().unwrap(), None)
        .await
        .unwrap();
    let (c, _) = a.join(&b.pair(server.bound).unwrap().0).await.unwrap();
    let d = server.accept().await.unwrap();
    let tx = c.wire.open("hive").unwrap();
    let rx = d.wire.accept().await.unwrap();
    let aid = HiveNodeId("A".into());
    let bid = HiveNodeId("B".into());
    let (mut tx, mut rx) =
        tokio::try_join!(HiveLink::connect(tx, &aid), HiveLink::connect(rx, &bid)).unwrap();
    let batch = large_batch();
    let send = tx.write_batch(&batch);
    tokio::pin!(send);
    assert!(timeout(Duration::from_millis(30), &mut send).await.is_err());
    timeout(Duration::from_secs(5), async {
        tokio::join!(async { send.await.unwrap() }, async {
            for i in 1..=4 {
                let f = rx.read().await.unwrap();
                assert_eq!(f[2][0][0], i);
                if i == 4 {
                    assert_eq!(f[2][0][1], "大".repeat(WINDOW));
                }
            }
        });
    })
    .await
    .unwrap();
}

#[test]
fn journal_survives_trim_replay_and_partial_delivery() {
    let mut a = node();
    let body = json!({"s":"x\n😀", "v":[1,2,3]});
    a.send("B", body.clone());
    a.forget("B");
    a.send("B", body.clone());
    let disk = serde_json::to_vec(&a.journal).unwrap();
    let recovered = HiveNode::restore(a.id, a.journal).unwrap();
    assert_eq!(serde_json::to_vec(&recovered.journal).unwrap(), disk);
    assert_eq!(
        recovered.feed("A/to/B").unwrap().after(0, 1).0,
        vec![json!([2,body,{"b":"e"}])]
    );
    let mut b = HiveNode::new(HiveNodeId("B".into()));
    b.link("A");
    b.listen("A");
    b.drain();
    b.receive(
        "A",
        json!(["data",1,[[2,body,{"b":"e"}]],{"epoch":"e","floor":1,"head":2}]),
    )
    .unwrap();
    let saved = serde_json::to_vec(&b.journal).unwrap();
    b.journal.pop();
    let mut replay = HiveNode::restore(b.id, b.journal).unwrap();
    assert!(matches!(&replay.drain()[..],[Event::Message(_,v)] if *v==body));
    assert_eq!(serde_json::to_vec(&replay.journal).unwrap(), saved);
    let mut again = HiveNode::restore(replay.id, serde_json::from_slice(&saved).unwrap()).unwrap();
    assert!(again.drain().is_empty());
}
