use dsh_protocol::hive::{Cursor, Event, HiveNode, Journal, size_of};
use dsh_types::HiveNodeId;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};
fn trace(e: Event) -> Value {
    match e {
        Event::Frame(peer, f) => json!(["frame", peer, f]),
        Event::Message(peer, m) => json!(["message", peer, m]),
        Event::Entries {
            feed,
            entries,
            reset,
            head,
            ..
        } => json!(["entries", feed, entries, reset, head]),
        Event::Gone(f) => json!(["gone", f]),
        Event::Rival => panic!("rival"),
    }
}
#[test]
fn hive_conformance() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../../fixtures/hive_conformance.json")).unwrap();
    assert_eq!(cases.len(), 16);
    let mut count = 0;
    for (seed, case) in cases.iter().enumerate() {
        let name = case["node"].as_str().unwrap();
        let at = Arc::new(AtomicU64::new(0));
        let minted = Arc::new(AtomicU64::new(0));
        let clock = Arc::new(AtomicU64::new(0));
        let boot = |journal: Journal| {
            let (a, m, c, n) = (at.clone(), minted.clone(), clock.clone(), name.to_owned());
            let mut h = HiveNode::with_sources(
                HiveNodeId(name.into()),
                journal,
                move || c.fetch_add(1, Relaxed) + 1,
                move || format!("{n}{}", m.fetch_add(1, Relaxed) + 1),
                move || a.load(Relaxed),
            )
            .unwrap();
            h.set_policy(|_, _| true);
            h
        };
        let mut h = boot(vec![]);
        for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            count += 1;
            at.store(step["at"].as_u64().unwrap(), Relaxed);
            let d = &step["do"];
            let arg = || d[1].as_str().unwrap();
            match d[0].as_str().unwrap() {
                "link" => h.link(arg()),
                "down" => h.disconnect(arg()),
                "restart" => h = boot(serde_json::from_value(d[1].clone()).unwrap()),
                "put" => {
                    h.put(arg(), d[2].clone(), d[3].clone(), 6);
                }
                "listen" => {
                    h.listen(arg());
                }
                "read" => {
                    h.subscribe(arg(), Cursor::default());
                }
                "send" => {
                    h.send(arg(), d[2].clone());
                }
                "receive" => h.receive(arg(), d[2].clone()).unwrap(),
                other => panic!("{other}"),
            }
            let out: Vec<_> = h.drain().into_iter().map(trace).collect();
            assert_eq!(
                Value::Array(out).to_string(),
                step["out"].to_string(),
                "seed {seed}, step {i}: {d}"
            );
        }
        assert_eq!(
            json!(h.journal).to_string(),
            case["journal"].to_string(),
            "journal {seed}"
        );
    }
    assert_eq!(count, 1497);
    println!("16 traces / {count} steps / 16 journals");
}
fn node() -> HiveNode {
    let mut n = HiveNode::new(HiveNodeId("R".into()));
    n.link("A");
    n.link("B");
    n.drain();
    n
}
#[test]
fn g2_01_forget_keeps_head() {
    let mut n = node();
    n.send("B", json!(1));
    n.send("B", json!(2));
    n.forget("B");
    assert_eq!(n.send("B", json!(3)), 3);
    let f = n.feed("R/to/B").unwrap();
    assert_eq!(f.floor, 2);
    assert_eq!(f.after(0, 4096).0.len(), 1);
}
#[test]
fn g2_03_close_releases_flight() {
    let mut n = node();
    let text = "😀".repeat(10000);
    assert_eq!(size_of(&json!([1, text])), 20006);
    n.put("hive", json!(text), Value::Null, 6);
    n.put("talk", json!("next"), Value::Null, 6);
    for (ch, feed) in [(1, "R/hive"), (2, "R/talk")] {
        n.receive("B", json!(["open", ch, feed])).unwrap();
    }
    n.drain();
    assert_eq!(n.flight("B").unwrap().0, 20006);
    n.receive("B", json!(["close", 1])).unwrap();
    assert_eq!(
        trace(n.drain().pop().unwrap()),
        json!(["frame", "B", ["data", 2, [[1, "next"]]]])
    );
}
#[test]
fn g2_13_relay_slowest_reader() {
    let mut n = node();
    let name = "A/to/B";
    for ch in [1, 2] {
        n.receive("B", json!(["open", ch, name])).unwrap();
    }
    n.drain();
    n.receive(
        "A",
        json!(["data",1,[[1,"one"],[2,"two"]],{"head":2,"epoch":"e","floor":0}]),
    )
    .unwrap();
    n.drain();
    n.receive("B", json!(["ack", 1, "e", 2])).unwrap();
    assert_eq!(
        trace(n.drain().pop().unwrap()),
        json!(["frame", "A", ["ack", 1, "e", 2]])
    );
    assert_eq!(n.feed(name).unwrap().floor, 0);
    n.receive("B", json!(["ack", 2, "e", 1])).unwrap();
    assert_eq!(n.feed(name).unwrap().floor, 1);
    n.receive("B", json!(["close", 2])).unwrap();
    assert_eq!(n.feed(name).unwrap().floor, 2);
    n.receive("B", json!(["open",2,name,{"epoch":"e","after":2,"done":2}]))
        .unwrap();
    n.receive(
        "A",
        json!(["data",1,[[1,"new"]],{"head":1,"epoch":"new","floor":0}]),
    )
    .unwrap();
    n.receive("B", json!(["close", 2])).unwrap();
    n.drain();
    assert_eq!(
        n.feed(name).unwrap().after(0, 100).0,
        vec![json!([1, "new"])]
    );
}
#[test]
fn private_feeds_never_relay() {
    let mut n = node();
    n.put("s/1", json!("private"), Value::Null, 1);
    for f in ["R/s/1", "A/s/1", "A/b/file"] {
        n.receive("B", json!(["open", 1, f])).unwrap();
        assert_eq!(
            n.drain().into_iter().map(trace).collect::<Vec<_>>(),
            vec![json!(["frame", "B", ["data", 1, null]])]
        );
    }
}
#[test]
fn flight_window_grows_then_backs_off_and_messages_bypass_it() {
    let t = Arc::new(AtomicU64::new(0));
    let at = t.clone();
    let mut node = HiveNode::with_sources(
        HiveNodeId("A".into()),
        vec![],
        || 1,
        || "epoch".into(),
        move || at.load(Relaxed),
    )
    .unwrap();
    node.link("B");
    node.drain();
    for _ in 0..4 {
        node.put("talk", json!("😀".repeat(9000)), Value::Null, 10);
    }
    node.receive("B", json!(["open", 1, "A/talk"])).unwrap();
    node.drain();
    assert_eq!(node.flight("B"), Some((18006, 16384.)));
    node.send("B", json!("urgent"));
    node.receive("B", json!(["open", 2, "A/to/B"])).unwrap();
    let sent = trace(node.drain().pop().unwrap());
    assert_eq!(sent[2][2][0][1], "urgent");
    t.store(10, Relaxed);
    node.receive("B", json!(["ack", 1, "epoch", 1])).unwrap();
    node.drain();
    assert_eq!(node.flight("B"), Some((36012, 34390.)));
    t.store(200, Relaxed);
    node.receive("B", json!(["ack", 1, "epoch", 2])).unwrap();
    assert_eq!(node.flight("B"), Some((18006, 27512.)));
}
#[test]
fn stale_ack_and_unknown_frames_do_not_trim_new_epoch() {
    let mut n = node();
    n.send("B", json!("new"));
    let name = "R/to/B";
    let epoch = n.feed(name).unwrap().epoch.clone();
    n.receive("B", json!(["open", 1, name])).unwrap();
    n.drain();
    n.receive("B", json!(["ack", 1, "old", 1])).unwrap();
    n.receive("B", json!(["future-op", 1, epoch, 1])).unwrap();
    assert_eq!(n.feed(name).unwrap().floor, 0);
    n.receive("B", json!(["ack", 1, epoch, 1])).unwrap();
    assert_eq!(n.feed(name).unwrap().floor, 1);
}
