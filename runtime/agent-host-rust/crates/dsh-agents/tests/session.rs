use dsh_agents::{Hub, session::Attachment};
use dsh_types::TurnToken;
use serde_json::{Value, json};
use tokio::time::{Duration, timeout};
async fn call(h: &Hub, m: Value) -> Value {
    timeout(Duration::from_secs(8), h.execute(&m))
        .await
        .unwrap()
        .unwrap()
}
fn open(h: &Hub) -> Value {
    json!({"op":"open","backend":"mock","target":{"kind":"create","cwd":h.root}})
}
fn submit(k: &Value, id: &str, t: &str) -> Value {
    json!({"op":"submit","key":k,"input":{"clientMessageId":id,"text":t},"placement":"followup"})
}
async fn event(a: &mut Attachment, kind: &str) -> Value {
    timeout(Duration::from_secs(6), async {
        loop {
            let frame = a.events.recv().await.unwrap();
            if frame["events"][0]["type"] == kind {
                return frame["events"][0].clone();
            }
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn attachment_delivery_and_approval() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    let view = call(&h, open(&h)).await;
    let k = &view["key"];
    let actor = h.session(k.as_str().unwrap()).unwrap();
    let m = submit(k, "uncertain", "!uncertain");
    for _ in 0..2 {
        assert_eq!(h.execute(&m).await.unwrap_err().code, "submission-unknown")
    }
    assert_eq!(
        call(
            &h,
            json!({"op":"submission","key":k,"clientMessageId":"uncertain"})
        )
        .await["state"],
        "unknown"
    );
    assert_eq!(
        h.execute(&submit(k, "uncertain", "different"))
            .await
            .unwrap_err()
            .code,
        "input-id-conflict"
    );
    call(&h, submit(k, "first", "甲|乙|丙")).await;
    let mut a = actor.lock().unwrap().attach();
    let mut after = vec![];
    loop {
        let frame = a.events.recv().await.unwrap();
        after.extend(frame["events"].as_array().unwrap().clone());
        if after.last().unwrap()["type"] == "turn.end" {
            break;
        }
    }
    assert_eq!(
        a.high_water as usize,
        a.snapshot["events"].as_array().unwrap().len()
    );
    let mut union = a.snapshot["events"].as_array().unwrap().clone();
    union.extend(after);
    assert_eq!(union, actor.lock().unwrap().log);
    assert_eq!(
        union
            .iter()
            .filter(|v| v["type"] == "assistant.delta")
            .count(),
        3
    );
    let mut b = actor.lock().unwrap().attach();
    call(&h, submit(k, "p", "!permission")).await;
    let request = event(&mut a, "permission.request").await;
    assert_eq!(event(&mut b, "permission.request").await, request);
    let mut vote = json!({"op":"permission","key":k,"requestId":request["request"]["requestId"],"decision":{"kind":"allow-once"}});
    let first = vote.clone();
    vote["decision"]["kind"] = "reject".into();
    let (x, y) = tokio::join!(call(&h, first), call(&h, vote));
    assert!(
        (x == json!({}) && y["already"] == "allow-once")
            || (y == json!({}) && x["already"] == "reject")
    );
    assert_eq!(
        event(&mut a, "permission.settled").await,
        event(&mut b, "permission.settled").await
    );
    event(&mut a, "turn.end").await;
    call(&h, submit(k, "q", "!question")).await;
    let question = event(&mut a, "question.request").await;
    call(&h,json!({"op":"question","key":k,"requestId":question["request"]["requestId"],"answers":{"answers":[]}})).await;
    event(&mut a, "question.settled").await;
    h.close(k.as_str().unwrap()).unwrap();
    while let Some(row) = a.events.recv().await {
        if row["op"] == "closed" {
            assert!(a.events.recv().await.is_none());
            return;
        }
    }
    panic!("missing closed")
}
#[tokio::test]
async fn stale_interrupt_and_slots() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    call(&h, json!({"op":"settings","maxLive":1})).await;
    let v = call(&h, open(&h)).await;
    let key = &v["key"];
    let a = h.session(key.as_str().unwrap()).unwrap();
    let mut reader = a.lock().unwrap().attach();
    call(&h, submit(key, "1", "!hang")).await;
    let waiting = h.open(open(&h), true);
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    call(&h, json!({"op":"settings","maxLive":2})).await;
    let second = timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap();
    let waiter = h.open(open(&h), true);
    tokio::pin!(waiter);
    assert!(futures_util::poll!(&mut waiter).is_pending());
    h.close(&second).unwrap();
    timeout(Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
    let cancel = |n| json!({"op":"cancel","key":key,"target":{"instanceId":v["instanceId"],"turnToken":n},"cause":"interrupt"});
    assert_eq!(call(&h, cancel(1)).await["outcome"], "confirmed");
    event(&mut reader, "turn.end").await;
    call(&h, submit(key, "2", "!hang")).await;
    call(&h, submit(key, "3", "kept")).await;
    a.lock()
        .unwrap()
        .event(TurnToken(1), json!({"type":"turn.end"}));
    assert_eq!(a.lock().unwrap().active()["turnToken"], 2);
    assert_eq!(call(&h, cancel(1)).await["outcome"], "skipped");
    let mut user = cancel(2);
    user["cause"] = "user".into();
    assert_eq!(call(&h, user).await["stillQueued"], json!(["3"]));
    assert_eq!(
        event(&mut reader, "assistant.delta").await["delta"]["text"],
        "kept"
    );
}
#[tokio::test]
async fn room_generation_and_revision() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    let v = call(&h, open(&h)).await;
    let key = v["key"].as_str().unwrap();
    let r = call(
        &h,
        json!({"op":"room-open","agents":[key],"text":"stale","cwd":d.path()}),
    )
    .await;
    let id = r["room"].as_str().unwrap();
    call(&h, json!({"op":"room-say","room":id,"text":"全部停下"})).await;
    h.rooms.manage(id, "resume").unwrap();
    tokio::task::yield_now().await;
    assert!(h.session(key).unwrap().lock().unwrap().log.is_empty());
    let task = json!({"room":id,"take":"t1"});
    h.rooms
        .work(
            &h,
            key,
            &json!({"room":id,"add":[{"title":"fix"}],"take":"t1"}),
        )
        .await
        .unwrap();
    let old = h.rooms.fence(id, "t1").unwrap();
    h.rooms
        .work(&h, key, &json!({"room":id,"drop":"changed"}))
        .await
        .unwrap();
    h.rooms.work(&h, key, &task).await.unwrap();
    assert!(!h.rooms.finish(old, "stale", vec![]).await.unwrap());
    assert_eq!(h.rooms.view(id).unwrap()["tasks"]["t1"]["state"], "doing");
    let fence = h.rooms.fence(id, "t1").unwrap();
    call(&h, json!({"op":"room-stop","room":id})).await;
    h.rooms.manage(id, "resume").unwrap();
    assert!(!h.rooms.finish(fence, "stale", vec![]).await.unwrap());
    assert!(
        h.rooms
            .work(&h, key, &json!({"room":id,"done":"ok","made":["missing"]}))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn acp_ignored_cancel_and_fresh_process() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    let script = r#"const send=msg=>console.log(JSON.stringify({jsonrpc:'2.0',...msg}));require('readline').createInterface({input:process.stdin}).on('line',line=>{const {id,method,params}=JSON.parse(line);if(method==='initialize')send({id,result:{protocolVersion:1}});if(method==='session/new')send({id,result:{sessionId:'real-stdio'}});if(method==='session/prompt'){send({method:'session/update',params:{update:{sessionUpdate:'agent_message_chunk',content:{text:params.prompt[0].text}}}});if(params.prompt[0].text!=='hang')send({id,result:{stopReason:'end_turn'}})}})"#;
    let spec=call(&h,json!({"op":"custom-agent-add","agent":{"label":"fixture","command":"node","args":["-e",script]}})).await;
    let v = call(
        &h,
        json!({"op":"open","backend":spec["id"],"target":{"kind":"create","cwd":d.path()}}),
    )
    .await;
    let key = &v["key"];
    let mut stream = h
        .session(key.as_str().unwrap())
        .unwrap()
        .lock()
        .unwrap()
        .attach();
    call(&h, submit(key, "a", "hang")).await;
    event(&mut stream, "assistant.delta").await;
    let result = call(
        &h,
        json!({"op":"cancel","key":key,"target":{"instanceId":v["instanceId"],"turnToken":1}}),
    )
    .await;
    assert_eq!(result["outcome"], "confirmed");
    event(&mut stream, "turn.end").await;
    call(&h, submit(key, "b", "fresh")).await;
    assert_eq!(
        event(&mut stream, "assistant.delta").await["delta"]["text"],
        "fresh"
    );
    event(&mut stream, "turn.end").await;
    h.close(key.as_str().unwrap()).unwrap();
}

#[tokio::test]
async fn resume_serializes_and_evicts_only_idle() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    call(&h, json!({"op":"settings","maxLive":1})).await;
    let old = call(&h, open(&h)).await;
    let actor = h.session(old["key"].as_str().unwrap()).unwrap();
    let mut attached = actor.lock().unwrap().attach();
    assert_eq!(
        h.execute(&open(&h)).await.unwrap_err().code,
        "too-many-sessions"
    );
    call(&h, submit(&old["key"], "a", "remember")).await;
    event(&mut attached, "turn.end").await;
    drop(attached);
    let other = call(&h, open(&h)).await;
    assert_ne!(old["key"], other["key"]);
    assert!(actor.lock().unwrap().closed);
    let resume = json!({"op":"open","backend":"mock","target":{"kind":"resume","sessionId":old["sessionId"],"cwd":d.path()}});
    let (a, b) = tokio::join!(call(&h, resume.clone()), call(&h, resume));
    assert_eq!(a["instanceId"], b["instanceId"]);
    assert_ne!(a["instanceId"], old["instanceId"]);
    assert_eq!(a["key"], old["key"]);
    assert!(
        a["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["text"] == "remember")
    );
}
#[tokio::test]
async fn blocked_room_wake_is_invalidated_before_slot_release() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    call(&h, json!({"op":"settings","maxLive":1})).await;
    let session = call(&h, open(&h)).await;
    let room = call(
        &h,
        json!({"op":"room-open","agents":["mock"],"text":"old","cwd":d.path()}),
    )
    .await;
    tokio::task::yield_now().await;
    call(&h, json!({"op":"room-stop","room":room["room"]})).await;
    h.rooms
        .manage(room["room"].as_str().unwrap(), "resume")
        .unwrap();
    h.close(session["key"].as_str().unwrap()).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(h.live(), json!([]));
}
#[tokio::test]
async fn room_turns_keep_sender_and_cannot_revive_paused_room() {
    let d = tempfile::tempdir().unwrap();
    let h = Hub::simulation(d.path()).unwrap();
    let key = call(&h, open(&h)).await["key"].as_str().unwrap().to_owned();
    let actor = h.session(&key).unwrap();
    let mut a = actor.lock().unwrap().attach();
    let r = call(
        &h,
        json!({"op":"room-open","agents":[key],"text":"one|two","cwd":d.path()}),
    )
    .await;
    let id = r["room"].as_str().unwrap();
    event(&mut a, "turn.end").await;
    timeout(Duration::from_secs(1), async {
        while h.rooms.view(id).unwrap()["messages"]
            .as_array()
            .unwrap()
            .len()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let msg = &h.rooms.view(id).unwrap()["messages"][1];
    assert_eq!(msg["from"], key);
    assert_eq!(msg["text"], "one|two");
    let args = json!({"to":format!("room/{id}"),"message":"hello"});
    h.peers.call(&h, &key, "send", &args).await.unwrap();
    assert_eq!(h.rooms.view(id).unwrap()["messages"][2]["from"], key);
    call(
        &h,
        json!({"op":"room-say","room":id,"text":"!hang","to":key}),
    )
    .await;
    event(&mut a, "turn.start").await;
    call(&h, json!({"op":"room-stop","room":id})).await;
    event(&mut a, "turn.end").await;
    assert!(h.peers.call(&h, &key, "send", &args).await.is_err());
    assert_eq!(h.rooms.view(id).unwrap()["paused"], true);
    assert_eq!(
        h.rooms.view(id).unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert!(
        h.peers
            .call(&h, &key, "work", &json!({"with":[2]}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn host_restart_preview_resume_and_new_instance() {
    let dir = tempfile::tempdir().unwrap();
    let old = {
        let h = Hub::simulation(dir.path()).unwrap();
        let view = call(&h, open(&h)).await;
        let key = view["key"].as_str().unwrap();
        let mut a = h.session(key).unwrap().lock().unwrap().attach();
        call(&h, submit(&view["key"], "before", "saved")).await;
        event(&mut a, "turn.end").await;
        call(&h, json!({"op":"close","key":key})).await;
        view
    };
    let h = Hub::simulation(dir.path()).unwrap();
    let preview = call(
        &h,
        json!({"op":"preview","backend":"mock","sessionId":old["sessionId"],"limit":1}),
    )
    .await;
    assert_eq!(preview["events"][0]["type"], "turn.end");
    assert_eq!(preview["hasEarlier"], true);
    let resumed=call(&h,json!({"op":"open","backend":"mock","target":{"kind":"resume","sessionId":old["sessionId"],"cwd":dir.path()}})).await;
    assert_ne!(resumed["instanceId"], old["instanceId"]);
    assert_eq!(
        resumed["events"].as_array().unwrap().last().unwrap()["turn"],
        1
    );
    let mut a = h
        .session(old["key"].as_str().unwrap())
        .unwrap()
        .lock()
        .unwrap()
        .attach();
    call(&h, submit(&old["key"], "after", "fresh")).await;
    assert_eq!(event(&mut a, "turn.end").await["turn"], 2);
}

#[tokio::test]
async fn hive_ask_requires_offered_option_and_advances_one_part() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::simulation(dir.path()).unwrap();
    let view = call(&hub, open(&hub)).await;
    let key = &view["key"];
    let actor = hub.session(key.as_str().unwrap()).unwrap();
    let mut stream = actor.lock().unwrap().attach();
    call(&hub, submit(key, "first", "!permission")).await;
    let event_row = event(&mut stream, "permission.request").await;
    let id = &event_row["request"]["requestId"];
    let mut answer = json!({"op":"ask-answer","key":key,"ask":id,"option":"not-offered"});
    assert_eq!(hub.execute(&answer).await.unwrap_err().code, "bad-request");
    answer["option"] = "allow-once".into();
    assert_eq!(call(&hub, answer.clone()).await, json!({}));
    assert_eq!(call(&hub, answer).await, json!({"already":true}));
    event(&mut stream, "turn.end").await;
    call(&hub, submit(key, "second", "!question")).await;
    let row = event(&mut stream, "question.request").await;
    let id = row["request"]["requestId"].as_str().unwrap();
    let ask = |part: usize| json!({"op":"ask-answer","key":key,"ask":format!("{id}#{part}"),"option":"0"});
    assert_eq!(call(&hub, ask(0)).await, json!({}));
    assert_eq!(call(&hub, ask(0)).await, json!({"already":true}));
    assert_eq!(
        actor.lock().unwrap().describe()["asks"][0]["id"],
        format!("{id}#1")
    );
    assert_eq!(call(&hub, ask(1)).await, json!({}));
    let settled = event(&mut stream, "question.settled").await;
    assert_eq!(settled["outcome"]["answers"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn hive_replica_updates_existing_seats_and_applies_mode_on_owner() {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    let owner = Hub::simulation(left.path()).unwrap();
    let viewer = Hub::simulation(right.path()).unwrap();
    let key = call(&owner, open(&owner)).await["key"].clone();
    let room = call(&owner, json!({"op":"room-open","cwd":left.path(),"text":"seed","agents":[key,"mock"],"modes":{"mock":"original"}})).await["room"].as_str().unwrap().to_owned();
    let records = |hub: &Hub| -> Vec<dsh_protocol::room_log::Record> {
        hub.rooms
            .feed(hub, &format!("t/{room}"))
            .unwrap()
            .into_iter()
            .map(|record| serde_json::from_value(record).unwrap())
            .collect()
    };
    viewer
        .rooms
        .merge_records(&viewer, &room, records(&owner))
        .await
        .unwrap();
    for (seat, mode) in [
        (key.as_str().unwrap(), "active-sync"),
        ("mock", "on-open-sync"),
    ] {
        call(
            &viewer,
            json!({"op":"room-seat-mode","room":room,"seat":seat,"mode":mode}),
        )
        .await;
    }
    owner
        .rooms
        .merge_records(&owner, &room, records(&viewer))
        .await
        .unwrap();
    let attach = |key: &Value| json!({"op":"attach","key":key});
    assert_eq!(
        call(&owner, attach(&key)).await["capabilities"]["modes"]["current"],
        "active-sync"
    );
    for hub in [&owner, &viewer] {
        let seats = hub.rooms.view(&room).unwrap()["seats"].clone();
        assert_eq!(seats[key.as_str().unwrap()]["mode"], "active-sync");
        assert_eq!(seats["mock"]["mode"], "on-open-sync");
    }
    call(
        &owner,
        json!({"op":"room-say","room":room,"to":"mock","text":"start the unbound seat"}),
    )
    .await;
    let new_key = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(key) = owner.rooms.view(&room).unwrap()["seats"]["mock"]["key"].as_str() {
                break json!(key);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        call(&owner, attach(&new_key)).await["capabilities"]["modes"]["current"],
        "on-open-sync"
    );
}
