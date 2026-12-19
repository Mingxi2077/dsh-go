use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::time::{Duration, timeout};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

#[tokio::test]
async fn stalled_codex_does_not_block_channels_or_shutdown()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let hub = Hub::simulation(dir.path())?;
    crate::fixture_cli(
        &hub,
        "codex",
        r#"require('readline').createInterface({input:process.stdin}).on('line',line=>require('fs').writeFileSync('called',JSON.parse(line).method))"#,
    )?;
    let opening = hub.clone();
    let task = tokio::spawn(async move {
        opening
            .open(
                json!({"backend":"codex","target":{"kind":"create","cwd":opening.root}}),
                false,
            )
            .await
    });
    timeout(Duration::from_secs(5), async {
        while std::fs::read_to_string(dir.path().join("called"))
            .as_deref()
            .ok()
            != Some("initialize")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    for op in ["channels", "gateway-status"] {
        timeout(Duration::from_secs(1), hub.execute(&json!({"op":op}))).await??;
    }
    timeout(Duration::from_secs(1), hub.shutdown()).await??;
    assert_eq!(
        timeout(Duration::from_secs(1), task)
            .await??
            .unwrap_err()
            .code,
        "disposed"
    );
    assert_eq!(hub.live(), json!([]));
    Ok(())
}

#[tokio::test]
async fn starting_session_cannot_claim_a_switched_route() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let hub = Hub::simulation(dir.path())?;
    crate::fixture_cli(
        &hub,
        "codex",
        r#"
            const fs=require('fs');
            require('readline').createInterface({input:process.stdin}).on('line',line=>{
                const {id,method}=JSON.parse(line);
                if(method==='initialize') console.log(JSON.stringify({id,result:{}}));
                if(method==='thread/start') {
                    const poll=setInterval(()=>{
                        if(fs.existsSync('release')) {
                            clearInterval(poll);
                            console.log(JSON.stringify({id,result:{thread:{id:'stale'}}}));
                        }
                    },10);
                    fs.writeFileSync('opening','');
                }
            });"#,
    )?;
    let opening = hub.clone();
    let task = tokio::spawn(async move {
        opening
            .open(
                json!({"backend":"codex","target":{"kind":"create","cwd":opening.root}}),
                false,
            )
            .await
    });
    timeout(Duration::from_secs(5), async {
        while !dir.path().join("opening").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let saved=hub.execute(&json!({"op":"channel-save","name":"new","key":"fixture","transport":"direct","endpoints":{"responses":"https://example.org"}})).await?;
    hub.execute(&json!({"op":"channel-use","backend":"codex","channelId":saved["channel"]["id"]}))
        .await?;
    std::fs::write(dir.path().join("release"), "")?;
    assert_eq!(
        timeout(Duration::from_secs(3), task)
            .await??
            .unwrap_err()
            .code,
        "channel-changed"
    );
    assert_eq!(hub.live(), json!([]));
    hub.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn restart_live_finishes_after_websocket_disconnect() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let hub = Hub::simulation(dir.path())?;
    let saved=hub.execute(&json!({"op":"channel-save","name":"new","key":"fixture","transport":"direct","endpoints":{"anthropic":"https://example.org"}})).await?;
    for id in ["a", "b", "c"] {
        hub.open(
            json!({"backend":"claude","target":{"kind":"resume","sessionId":id,"cwd":dir.path()}}),
            false,
        )
        .await?;
    }
    let (release, gate) = tokio::sync::oneshot::channel();
    let first = hub
        .session("claude/a")?
        .lock()
        .unwrap()
        .shutdown
        .replace(gate)
        .unwrap();
    let host = crate::HostHttpService::new(hub.clone(), "test".into())?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut req = format!(
        "ws://{}/dsh-go/v1/agent-backends/channel",
        listener.local_addr()?
    )
    .into_client_request()?;
    req.headers_mut()
        .insert("authorization", "Bearer test".parse()?);
    let service = host.clone();
    let serving = tokio::spawn(async move { service.serve(listener).await });
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    ws.next().await.unwrap()?;
    ws.send(Message::Text(json!({"op":"channel-use","id":1,"channelId":saved["channel"]["id"],"backend":"claude","restartLive":true}).to_string().into())).await?;
    timeout(Duration::from_secs(3), first).await???;
    assert_eq!(hub.live().as_array().unwrap().len(), 2);
    ws.close(None).await?;
    timeout(Duration::from_secs(3), ws.next()).await?;
    release
        .send(Ok(()))
        .expect("restart must survive disconnect");
    let channels = timeout(
        Duration::from_secs(3),
        hub.execute(&json!({"op":"channels"})),
    )
    .await??;
    let row = channels["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["backend"] == "claude")
        .unwrap();
    assert_eq!(row["active"], saved["channel"]["id"]);
    assert_eq!(row["liveCount"], 0);
    assert_eq!(hub.live(), json!([]));
    host.shutdown();
    serving.await??;
    Ok(())
}
