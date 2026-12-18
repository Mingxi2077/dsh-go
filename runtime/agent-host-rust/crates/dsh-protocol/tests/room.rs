use dsh_protocol::room_log::{Record, Room, RoomLog};
use dsh_types::HiveHostId;
use serde_json::{Value, json};
#[test]
fn room_conformance() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../../fixtures/room_conformance.json")).unwrap();
    assert_eq!(cases.len(), 24);
    let mut total = 0;
    let mut seed = 48271u64;
    for case in cases {
        let mut records: Vec<Record> = serde_json::from_value(case["records"].clone()).unwrap();
        total += records.len();
        for round in 0..=12 {
            if round > 0 {
                for i in (1..records.len()).rev() {
                    seed = seed * 48271 % 2147483647;
                    records.swap(i, seed as usize % (i + 1));
                }
            }
            let mut log = Room::new(HiveHostId("z".into()));
            for r in &records {
                assert!(log.know(r.clone()));
                assert!(!log.know(r.clone()));
            }
            assert_eq!(log.about().unwrap()["title"], case["title"]);
            assert_eq!(log.paused(), case["paused"]);
            assert_eq!(json!(log.seats()), case["seats"]);
            assert_eq!(
                json!(log.all().iter().map(|r| &r.id).collect::<Vec<_>>()),
                case["order"]
            );
            let mut board = log.board();
            for task in &mut board {
                for key in ["details", "result", "question", "answer", "why", "since"] {
                    task.as_object_mut()
                        .unwrap()
                        .entry(key)
                        .or_insert(Value::Null);
                }
                task.as_object_mut()
                    .unwrap()
                    .entry("options")
                    .or_insert(json!([]));
            }
            assert_eq!(Value::Array(board), case["board"]);
        }
    }
    assert_eq!(total, 702);
    println!("24 cases / {total} records / 312 merges with duplicates");
}
#[test]
fn r17_branches_attachments_seat_mode_and_patch() {
    let mut room = Room::new(HiveHostId("x".into()));
    let put = |room: &mut Room, id: &str, clock: u64, body: Value| {
        let rec = Record {
            id: id.into(),
            at: (clock, HiveHostId("x".into())),
            time: clock,
            body: body.as_object().unwrap().clone(),
        };
        room.know(rec.clone());
        rec
    };
    put(&mut room, "1", 1, json!({"seat":{"id":"a","agent":"x"}}));
    put(
        &mut room,
        "2",
        2,
        json!({"seatMode":{"seat":"a","mode":"ask"}}),
    );
    put(&mut room, "3", 3, json!({"add":{"id":"x"},"by":"you"}));
    put(
        &mut room,
        "4",
        4,
        json!({"on":"3","task":"x","change":{"who":"a","state":"doing"}}),
    );
    put(
        &mut room,
        "5",
        5,
        json!({"task":"x","on":"4","change":{"step":1,"state":"future"}}),
    );
    assert_eq!(room.board()[0]["who"], "a");
    assert_eq!(room.board()[0]["state"], "doing");
    put(
        &mut room,
        "6",
        6,
        json!({"task":"x","on":"5","change":{"who":null,"state":null}}),
    );
    assert!(room.board()[0]["who"].is_null());
    assert!(room.board()[0]["state"].is_null());
    for id in ["\u{e000}", "😀"] {
        put(
            &mut room,
            id,
            7,
            json!({"by":"a","task":"x","on":"6","change":{"state":"done","result":id,"made":[{"host":"a","path":"foo","size":8}]}}),
        );
    }
    let chat = put(&mut room, "8", 8, json!({"say":"old"}));
    put(&mut room, "9", 9, json!({"say":"new"}));
    let before = room.board();
    room.compact(1);
    assert_eq!(room.board(), before);
    assert!(!room.know(chat.clone()));
    let replay = Record {
        id: "replay".into(),
        at: (7, HiveHostId("x".into())),
        time: 7,
        body: json!({"say":"replay"}).as_object().unwrap().clone(),
    };
    assert!(!room.know(replay));
    assert_eq!(room.all().len(), 9);
    assert_eq!(before[0]["made"][0]["path"], "foo");
    assert_eq!(before[0]["rev"], "😀");
    assert_eq!(before[0]["others"][0]["result"], "\u{e000}");
    assert_eq!(room.seats()[0]["mode"], "ask");
    put(
        &mut room,
        "10",
        10,
        json!({"task":"x","on":"\u{e000}","change":{"state":"open"}}),
    );
    assert_eq!(room.ready()[0]["rev"], "10");
}

#[test]
fn compaction_floor_only_filters_plain_chat() {
    let mut room = Room::new(HiveHostId("x".into()));
    let record = |id: &str, at, body: Value| Record {
        id: id.into(),
        at: (at, HiveHostId("x".into())),
        time: at,
        body: body.as_object().unwrap().clone(),
    };
    assert!(room.know(record("old", 5, json!({"say":"old"}))));
    room.compact(0);
    assert!(!room.know(record("late", 4, json!({"say":"late"}))));
    assert!(room.know(record("start", 1, json!({"say":"start","start":true}))));
    assert!(room.know(record(
        "file",
        2,
        json!({"say":"attached","files":["file-1"]})
    )));
    assert!(room.know(record("control", 3, json!({"say":"stop","paused":true}))));
    room.compact(0);
    assert_eq!(room.all().len(), 3);
    assert!(room.paused());
}
