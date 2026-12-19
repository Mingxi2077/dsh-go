use super::*;
use tokio::time::{Duration, timeout};
type Test = Result<(), Box<dyn std::error::Error>>;

async fn fixture(root: &Path) -> Result<Hub, Box<dyn std::error::Error>> {
    let hub = Hub::simulation(root)?;
    let records = [
        json!({"open":{"title":"room","cwd":root}}),
        json!({"seat":{"id":"a","agent":"mock"}}),
        json!({"seat":{"id":"b","agent":"mock"}}),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, body)| Record {
        id: format!("r{i}"),
        at: (i as u64 + 1, hub.rooms.host.clone()),
        time: 1,
        body: body.as_object().unwrap().clone(),
    })
    .collect();
    hub.rooms.merge_records(&hub, "r", records).await?;
    Ok(hub)
}
async fn settle(hub: &Hub) -> Test {
    timeout(Duration::from_secs(3), async {
        while hub.busy() || hub.active_sessions() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}
#[tokio::test]
async fn user_broadcast_explicit_and_renamed_mentions_exclude_agent_broadcast() -> Test {
    let root = tempfile::tempdir()?;
    let hub = fixture(root.path()).await?;
    hub.execute(&json!({"op":"room-seat-rename","room":"r","seat":"b","name":"新名字"}))
        .await?;
    for (text, to, counts) in [
        ("everyone", "", [1, 1]),
        ("@新名字", "a", [2, 1]),
        ("@新名字，继续", "", [2, 2]),
        ("@unknown", "", [3, 3]),
        ("@a", "新名字", [3, 4]),
        ("agent news", "", [3, 4]),
    ] {
        if text == "agent news" {
            let key = hub.rooms.view("r")?["seats"]["a"]["key"]
                .as_str()
                .unwrap()
                .to_string();
            hub.rooms.say_as(&hub, &key, "r", to, text)?;
        } else {
            hub.rooms.command(
                &hub,
                AgentOp::RoomSay,
                &json!({"room":"r","text":text,"to":to}),
            )?;
        }
        settle(&hub).await?;
        let seats = &hub.rooms.view("r")?["seats"];
        assert_eq!(
            ["a", "b"].map(
                |id| hub.session(s(&seats[id], "key")).map_or(0, |actor| actor
                    .lock()
                    .unwrap()
                    .log
                    .iter()
                    .filter(|e| e["type"] == "user.message")
                    .count())
            ),
            counts,
            "{text}"
        );
    }
    hub.shutdown().await?;
    Ok(())
}
#[tokio::test]
async fn binding_survives_restart_before_first_reply() -> Test {
    let root = tempfile::tempdir()?;
    let hub = fixture(root.path()).await?;
    let wake = hub.rooms.rooms.lock().unwrap()["r"].wake("a", "!hang");
    RoomsCoordinator::deliver(&hub, wake.clone()).await?;
    let key = hub.rooms.view("r")?["seats"]["a"]["key"].clone();
    assert!(key.is_string());
    hub.shutdown().await?;
    drop(hub);
    let restored = Hub::simulation(root.path())?;
    let seat = &restored.rooms.view("r")?["seats"]["a"];
    assert_eq!(seat["handle"], key);
    assert!(seat["key"].is_null());
    RoomsCoordinator::deliver(&restored, wake).await?;
    assert_eq!(restored.rooms.view("r")?["seats"]["a"]["key"], key);
    restored.shutdown().await?;
    Ok(())
}
#[tokio::test]
async fn failed_binding_commit_reclaims_created_session() -> Test {
    let root = tempfile::tempdir()?;
    let hub = fixture(root.path()).await?;
    let wake = hub.rooms.rooms.lock().unwrap()["r"].wake("a", "!hang");
    std::fs::rename(root.path().join("rooms.json"), root.path().join("old.json"))?;
    std::fs::create_dir(root.path().join("rooms.json"))?;
    assert!(RoomsCoordinator::deliver(&hub, wake).await.is_err());
    assert_eq!(hub.live(), json!([]));
    assert_eq!(
        hub.execute(&json!({"op":"sessions","backend":"mock"}))
            .await?["sessions"],
        json!([])
    );
    assert!(hub.rooms.view("r")?["seats"]["a"]["handle"].is_null());
    Ok(())
}
#[tokio::test]
async fn claude_first_resume_rebuilds_once_only_for_dead_session() -> Test {
    for reason in [
        "session not found",
        "No conversation found with session ID: gone",
        "stderr only",
        "ordinary failure",
    ] {
        let root = tempfile::tempdir()?;
        let hub = fixture(root.path()).await?;
        crate::fixture_cli(
            &hub,
            "claude",
            r#"
        const fs=require('fs');
        require('readline').createInterface({input:process.stdin}).once('line',line=>{
            const resume=process.argv.includes('--resume');
            const text=JSON.parse(line).message.content[0].text;
            fs.appendFileSync('attempts',(resume?'resume':'create')+':'+text+'\n');
            if(resume && text==='stderr only'){ console.error('Error: No conversation found with session ID: gone'); process.exit(1); }
            if(!resume) console.log(JSON.stringify({type:'assistant',message:{content:[{type:'text',text:'done'}]}}));
            console.log(JSON.stringify({type:'result',is_error:resume,result:text}));
        })"#,
        )?;
        hub.execute(&json!({"op":"room-seat-rebind","room":"r","seat":"a","agent":"claude","session":"claude/gone","cwd":root.path()})).await?;
        let wake = hub.rooms.rooms.lock().unwrap()["r"].wake("a", reason);
        let mut changes = hub.rooms.changes();
        RoomsCoordinator::deliver(&hub, wake).await?;
        let dead = reason != "ordinary failure";
        timeout(Duration::from_secs(4), async {
            loop {
                changes.changed().await.unwrap();
                if dead {
                    if hub.rooms.view("r").unwrap()["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["text"] == "done")
                    {
                        break;
                    }
                } else if hub.active_sessions() == 0 {
                    break;
                }
            }
        })
        .await?;
        let attempts = std::fs::read_to_string(root.path().join("attempts"))?;
        assert_eq!(
            attempts,
            if dead {
                format!("resume:{reason}\ncreate:{reason}\n")
            } else {
                format!("resume:{reason}\n")
            }
        );
        assert_eq!(
            hub.rooms.view("r")?["seats"]["a"]["handle"] != "claude/gone",
            dead
        );
        assert_eq!(hub.live().as_array().unwrap().len(), 1);
        hub.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn stale_dead_resume_cannot_close_a_newer_turn() -> Test {
    let root = tempfile::tempdir()?;
    let hub = fixture(root.path()).await?;
    let wake = hub.rooms.rooms.lock().unwrap()["r"].wake("a", "PASS");
    RoomsCoordinator::deliver(&hub, wake.clone()).await?;
    settle(&hub).await?;
    let key = hub.rooms.view("r")?["seats"]["a"]["key"]
        .as_str()
        .unwrap()
        .to_string();
    let actor = hub.session(&key)?;
    let instance = actor.lock().unwrap().instance;
    actor
        .lock()
        .unwrap()
        .submit(&json!({"input":{"text":"!hang","clientMessageId":"new"}}))?;
    RoomsCoordinator::rebuild(&hub, wake, &key, (instance, dsh_types::TurnToken(1))).await?;
    assert_eq!(hub.rooms.view("r")?["seats"]["a"]["handle"], key);
    assert!(!actor.lock().unwrap().closed);
    hub.shutdown().await?;
    Ok(())
}
