use dsh_agents::{Hub, peers::AskRoot};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;
async fn opened(hub: &Hub) -> String {
    hub.open(
        json!({"backend":"mock","target":{"kind":"create","cwd":hub.root}}),
        false,
    )
    .await
    .unwrap()
}
async fn until(f: impl Fn() -> bool) {
    timeout(Duration::from_secs(4), async {
        while !f() {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn closing_caller_refunds_pending_open() {
    let dir = tempfile::tempdir().unwrap();
    let h = Hub::simulation(dir.path()).unwrap();
    let caller = opened(&h).await;
    let root = h.peers.root(&caller);
    h.execute(&json!({"op":"settings","maxLive":1}))
        .await
        .unwrap();
    let msg = json!({"to":"mock","message":"test"});
    let pending = h.peers.call(&h, &caller, "send", &msg);
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert_eq!(root.available(), 19);
    h.close(&caller).unwrap();
    assert!(pending.await.is_err());
    assert_eq!(root.available(), 20);
    assert_eq!(h.live(), json!([]));
}

#[tokio::test]
async fn queued_ask_switches_budget_only_at_turn_start() {
    let dir = tempfile::tempdir().unwrap();
    let h = Hub::simulation(dir.path()).unwrap();
    let source = opened(&h).await;
    let target = opened(&h).await;
    let actor = h.session(&target).unwrap();
    let send = |id: &str, text: &str| json!({"op":"submit","key":target,"input":{"clientMessageId":id,"text":text}});
    h.execute(&send("old", "!hang")).await.unwrap();
    let active = actor.lock().unwrap().describe();
    h.peers
        .call(
            &h,
            &source,
            "send",
            &json!({"to":target,"message":"queued"}),
        )
        .await
        .unwrap();
    assert_eq!(h.peers.root(&source).available(), 19);
    assert_eq!(h.peers.root(&target).available(), 20);
    h.execute(&json!({"op":"cancel","key":target,"target":{"instanceId":active["instanceId"],"turnToken":active["activeTurn"]["turnToken"]}})).await.unwrap();
    until(|| h.peers.root(&target).available() == 19).await;
    h.execute(&send("fresh", "new")).await.unwrap();
    until(|| h.peers.root(&target).available() == 20).await;
    assert_eq!(h.peers.root(&source).available(), 19);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_exact_limits() {
    for (root, n) in [(AskRoot::default(), 20), (AskRoot::room(), 60)] {
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..120 {
            let root = root.clone();
            jobs.spawn(async move {
                let mut r = root.reserve(false)?;
                tokio::task::yield_now().await;
                r.deliver();
                Ok::<_, dsh_agents::ChannelError>(())
            });
        }
        let mut ok = 0;
        while let Some(result) = jobs.join_next().await {
            match result.unwrap() {
                Ok(()) => ok += 1,
                Err(e) => assert_eq!(e.code, "budget-exhausted"),
            }
        }
        assert_eq!(ok, n);
        assert_eq!(root.available(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn wait_deadline_and_silent_peer() {
    let d = tempfile::tempdir().unwrap();
    let hub = Hub::simulation(d.path()).unwrap();
    let caller = opened(&hub).await;
    let start = tokio::time::Instant::now();
    assert_eq!(
        hub.peers.wait(&caller, 300).await.unwrap(),
        "No answer yet."
    );
    assert_eq!(start.elapsed(), Duration::from_secs(150));
    let other = opened(&hub).await;
    hub.execute(&json!({"op":"submit","key":other,"input":{"text":"!hang","clientMessageId":"x"}}))
        .await
        .unwrap();
    let actor = hub.session(&other).unwrap();
    actor.lock().unwrap().touched -= 91_000;
    let rows: Value = serde_json::from_str(
        &hub.peers
            .call(&hub, &caller, "peers", &json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["key"] == other && r["still"].is_number())
    );
    hub.close(&other).unwrap();
}

#[tokio::test]
async fn cancelled_turn_refunds_slow_send_before_resize() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let h = Hub::simulation(dir.path())?;
    let caller = opened(&h).await;
    h.execute(&json!({"op":"settings","maxLive":1})).await?;
    h.execute(
        &json!({"op":"submit","key":caller,"input":{"clientMessageId":"busy","text":"!hang"}}),
    )
    .await?;
    let active = h.session(&caller)?.lock().map_err(|_| "actor")?.describe();
    let root = h.peers.root(&caller);
    let msg = json!({"to":"mock","message":"old"});
    let pending = h.peers.call(&h, &caller, "send", &msg);
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert_eq!(root.available(), 19);
    h.execute(&json!({"op":"cancel","key":caller,"target":{"instanceId":active["instanceId"],"turnToken":active["activeTurn"]["turnToken"]}})).await?;
    h.execute(&json!({"op":"settings","maxLive":2})).await?;
    assert!(pending.await.is_err());
    assert_eq!(root.available(), 20);
    assert_eq!(h.live().as_array().map(Vec::len), Some(1));
    Ok(())
}
