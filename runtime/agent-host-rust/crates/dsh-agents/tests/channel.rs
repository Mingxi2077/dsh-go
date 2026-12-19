use dsh_agents::{HostHttpService, Hub, PeerContext};
use dsh_types::{GatewayDeviceId, UiSessionSnapshot};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Instant;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    time::{Duration, timeout},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
const BASE: &str = "/dsh-go/v1/agent-backends";
fn peer() -> PeerContext {
    PeerContext {
        device: GatewayDeviceId::from_public_key(&[7; 32]),
    }
}
async fn serve(host: &HostHttpService) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let host = host.clone();
    tokio::spawn(async move { host.serve(l).await.unwrap() });
    format!("http://{addr}")
}
async fn wire(host: &HostHttpService) -> dsh_agents::WireIo {
    let (tx, mut from_host) = tokio::sync::mpsc::unbounded_channel();
    let (host_end, host_in) = dsh_agents::WireIo::new(1, tx);
    let (tx, mut from_client) = tokio::sync::mpsc::unbounded_channel();
    let (client, client_in) = dsh_agents::WireIo::new(1, tx);
    tokio::spawn(async move {
        while let Some(frame) = from_host.recv().await {
            client_in.accept(frame).unwrap()
        }
    });
    tokio::spawn(async move {
        while let Some(frame) = from_client.recv().await {
            host_in.accept(frame).unwrap()
        }
    });
    let host = host.clone();
    tokio::spawn(async move { host.serve_virtual_stream(host_end, peer()).await.unwrap() });
    client
}
async fn recv<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> Value {
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}
#[async_trait::async_trait]
trait Rpc {
    async fn request(&mut self, m: Value) -> Value;
}
#[async_trait::async_trait]
impl<S: AsyncRead + AsyncWrite + Unpin + Send> Rpc for WebSocketStream<S> {
    async fn request(&mut self, m: Value) -> Value {
        self.send(Message::text(m.to_string())).await.unwrap();
        loop {
            let res = recv(self).await;
            if res.get("id") == m.get("id") {
                return res;
            }
        }
    }
}
#[tokio::test]
async fn auth_split_utf8_and_snapshot() {
    let d = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(d.path()).unwrap(), "test".into()).unwrap();
    let base = serve(&host).await;
    let client = reqwest::Client::new();
    let url = format!("{base}/desktop/ui-snapshot");
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    let mut stream = wire(&host).await;
    let body = json!({"op":"link","node":"手机"}).to_string();
    let req = format!(
        "POST {BASE}/command HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    for b in req.bytes() {
        stream.write_all(&[b]).await.unwrap();
        tokio::task::yield_now().await
    }
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    assert!(text.contains("\"ok\":true"), "{text}");
    let snapshot = UiSessionSnapshot {
        folded: true,
        ..Default::default()
    };
    let mut elapsed = vec![];
    for _ in 0..30 {
        let start = Instant::now();
        let res = client
            .put(&url)
            .bearer_auth("test")
            .json(&snapshot)
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success());
        res.bytes().await.unwrap();
        elapsed.push(start.elapsed().as_micros());
        let start = Instant::now();
        let got = client
            .get(&url)
            .bearer_auth("test")
            .send()
            .await
            .unwrap()
            .json::<UiSessionSnapshot>()
            .await
            .unwrap();
        elapsed.push(start.elapsed().as_micros());
        assert_eq!(got, snapshot)
    }
    elapsed.sort();
    println!(
        "snapshot (loopback, us) median={} p95={} max={}",
        elapsed[30], elapsed[56], elapsed[59]
    );
    host.flush_snapshot().await.unwrap();
    let reloaded = HostHttpService::new(host.hub.clone(), "other".into()).unwrap();
    assert_eq!(*reloaded.snapshot(), snapshot);
}

#[tokio::test]
async fn ws_race_feed_sse_and_close() {
    let d = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(d.path()).unwrap(), "test".into()).unwrap();
    let base = serve(&host).await;
    let (mut ws, _) =
        tokio_tungstenite::client_async(format!("ws://localhost{BASE}/channel"), wire(&host).await)
            .await
            .unwrap();
    recv(&mut ws).await;
    let opened = ws
        .request(
            json!({"id":1,"op":"open","backend":"mock","target":{"kind":"create","cwd":d.path()}}),
        )
        .await;
    let key = opened["result"]["key"].as_str().unwrap();
    // Place both frames in a single write, before the prepare future can complete.
    ws.feed(Message::text(
        json!({"id":2,"op":"attach","key":key}).to_string(),
    ))
    .await
    .unwrap();
    ws.send(Message::text(
        json!({"id":3,"op":"detach","key":key}).to_string(),
    ))
    .await
    .unwrap();
    let cancelled = recv(&mut ws).await;
    assert_eq!(
        cancelled["error"]["code"], "attachment-cancelled",
        "{cancelled}"
    );
    assert_eq!(recv(&mut ws).await["id"], 3);
    let linked = ws.request(json!({"op":"link","id":4,"node":"phone"})).await;
    assert_eq!(recv(&mut ws).await[0], "node");
    let feed = format!("{}/s/{key}", linked["result"]["node"].as_str().unwrap());
    ws.send(Message::text(json!(["open", 8, feed, {}]).to_string()))
        .await
        .unwrap();
    let seed = recv(&mut ws).await;
    assert_eq!(seed[0], "data");
    assert_eq!(seed[3]["head"], 0);
    let client = reqwest::Client::new();
    let mut sse = client
        .get(format!("{base}{BASE}/events"))
        .bearer_auth("test")
        .query(&[("key", key)])
        .send()
        .await
        .unwrap();
    let first = String::from_utf8(sse.chunk().await.unwrap().unwrap().to_vec()).unwrap();
    assert!(first.contains(key));
    let image = json!({"mediaType":"image/gif","base64":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="});
    host.hub.execute(&json!({"op":"submit","key":key,"input":{"text":"abc|def\n汉字","clientMessageId":"a","images":[image]}})).await.unwrap();
    let mut position = 0;
    let mut text = String::new();
    let mut image_id = Value::Null;
    loop {
        let row = recv(&mut ws).await;
        assert_eq!(row[1], 8);
        position += 1;
        assert_eq!(row[2][0][0], position);
        let e = &row[2][0][1];
        if e["type"] == "user.message" {
            image_id = e["images"][0]["id"].clone()
        }
        if e["type"] == "turn.end" {
            break;
        }
        if e["type"] == "assistant.delta" {
            text += e["delta"]["text"].as_str().unwrap()
        }
    }
    assert_eq!(text, "abc|def\n汉字");
    let event = String::from_utf8(sse.chunk().await.unwrap().unwrap().to_vec()).unwrap();
    assert!(event.contains("input.delivery"));
    let image = client
        .get(format!("{base}{BASE}/image"))
        .bearer_auth("test")
        .query(&[("key", key), ("id", image_id.as_str().unwrap())])
        .send()
        .await
        .unwrap();
    assert_eq!(image.headers()["content-type"], "image/gif");
    assert!(image.bytes().await.unwrap().starts_with(b"GIF89a"));
    ws.close(None).await.unwrap();
    assert!(host.hub.session(key).is_ok());
    host.hub.close(key).unwrap();
    let mut tail = vec![];
    while let Some(chunk) = sse.chunk().await.unwrap() {
        tail.extend_from_slice(&chunk)
    }
    assert!(String::from_utf8(tail).unwrap().contains("closed"));
}
#[tokio::test]
async fn gateway_sse_and_http_errors() {
    let d = tempfile::tempdir().unwrap();
    let hub = Hub::simulation(d.path()).unwrap();
    let gateway = dsh_agents::gateway::GatewayRegistry::new(
        d.path(),
        [1; 32],
        "test",
        443,
        vec!["127.0.0.1:443".into()],
    )
    .unwrap();
    let host = HostHttpService::new(hub, "test".into())
        .unwrap()
        .with_gateway(std::sync::Arc::new(gateway));
    let base = serve(&host).await;
    let http = reqwest::Client::new();
    let gateway = format!("{base}/dsh-go/v1/gateway");
    let mut sse = http
        .get(format!("{gateway}?watch=1"))
        .bearer_auth("test")
        .send()
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&sse.chunk().await.unwrap().unwrap()).contains("\"pairing\":null")
    );
    http.post(&gateway)
        .bearer_auth("test")
        .json(&json!({"action":"pair"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&sse.chunk().await.unwrap().unwrap()).contains("dshgo://pair?v=1")
    );
    let url = format!("{base}{BASE}");
    assert_eq!(
        http.get(format!("{url}?only=oops"))
            .bearer_auth("test")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        http.get(format!("{url}/sessions?backend=unknown"))
            .bearer_auth("test")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.post(&url)
            .bearer_auth("test")
            .send()
            .await
            .unwrap()
            .status(),
        405
    );
    assert_eq!(
        http.post(&gateway)
            .bearer_auth("test")
            .body(vec![1; 4097])
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(
        http.post(format!("{url}/command"))
            .bearer_auth("test")
            .body(vec![1; 4 * 1024 * 1024 + 1])
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(
        http.post(format!("{base}/dsh-go/v1/agent-host"))
            .bearer_auth("test")
            .json(&json!({"action":"stop"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert!(
        timeout(Duration::from_secs(1), sse.chunk())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn linked_talk_reports_ask_and_answer() {
    let dir = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(dir.path()).unwrap(), "test".into()).unwrap();
    let hub = &host.hub;
    let request = json!({"backend":"mock","target":{"kind":"create","cwd":dir.path()}});
    let a = hub.open(request.clone(), false).await.unwrap();
    let b = hub.open(request, false).await.unwrap();
    let (mut ws, _) =
        tokio_tungstenite::client_async(format!("ws://localhost{BASE}/channel"), wire(&host).await)
            .await
            .unwrap();
    recv(&mut ws).await;
    let link = ws.request(json!({"id":1,"op":"link","node":"phone"})).await;
    recv(&mut ws).await;
    let feed = format!("{}/talk", link["result"]["node"].as_str().unwrap());
    ws.send(Message::text(json!(["open", 9, feed, {}]).to_string()))
        .await
        .unwrap();
    assert_eq!(recv(&mut ws).await[3]["head"], 0);
    let id = hub
        .peers
        .call(hub, &a, "send", &json!({"to":b,"message":"question"}))
        .await
        .unwrap();
    let ask = tokio::time::timeout(std::time::Duration::from_secs(2), recv(&mut ws))
        .await
        .unwrap();
    assert_eq!(ask[2][0][1]["kind"], "ask");
    assert_eq!(ask[2][0][1]["ask"], id);
    hub.peers
        .call(hub, &b, "send", &json!({"reply_to":id,"message":"reply"}))
        .await
        .unwrap();
    let answer = recv(&mut ws).await;
    assert_eq!(answer[2][0][1]["kind"], "answer");
    assert_eq!(answer[2][0][1]["to"], a);
    assert_eq!(answer[2][0][1]["text"], "reply");
}

#[tokio::test]
async fn wire_credit_half_close_and_reset() {
    use dsh_protocol::wire::{CHUNK, Frame, Kind, WINDOW};
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (mut stream, ingress) = dsh_agents::WireIo::new(7, tx);
    let frame = |kind, content| Frame {
        stream: 7,
        kind,
        content,
    };
    stream.write_all(&vec![0; WINDOW]).await.unwrap();
    for _ in 0..WINDOW / CHUNK {
        let data = rx.recv().await.unwrap();
        assert_eq!(data.kind, Kind::Data);
        assert_eq!(data.content.len(), CHUNK);
    }
    let mut blocked = Box::pin(stream.write(b"abc"));
    assert!(futures_util::poll!(&mut blocked).is_pending());
    ingress
        .accept(frame(Kind::Credit, 2u32.to_be_bytes().to_vec()))
        .unwrap();
    assert_eq!(blocked.await.unwrap(), 2);
    assert_eq!(rx.recv().await.unwrap().content, b"ab");
    ingress.accept(frame(Kind::Data, vec![1; CHUNK])).unwrap();
    let mut part = vec![0; CHUNK];
    stream.read_exact(&mut part).await.unwrap();
    let credit = rx.recv().await.unwrap();
    assert_eq!(credit.kind, Kind::Credit);
    assert_eq!(credit.content, (CHUNK as u32).to_be_bytes());
    ingress.accept(frame(Kind::End, vec![])).unwrap();
    assert_eq!(stream.read(&mut part).await.unwrap(), 0);
    let mut blocked = Box::pin(stream.write(b"abc"));
    assert!(futures_util::poll!(&mut blocked).is_pending());
    ingress
        .accept(frame(Kind::Reset, b"gone".to_vec()))
        .unwrap();
    assert_eq!(
        blocked.await.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionReset
    );
}

async fn socket(
    base: &str,
) -> WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("{}{BASE}/channel", base.replace("http:", "ws:"))
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer test".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(recv(&mut ws).await, json!({"op":"ready","v":1}));
    ws
}

#[tokio::test]
async fn ws_read_buffer_is_not_a_frame_or_message_limit() {
    use dsh_agents::commands::MAX;
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    let d = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(d.path()).unwrap(), "test".into()).unwrap();
    let base = serve(&host).await;
    let mut ws = socket(&base).await;
    let frame = |size| {
        let mut text = String::from(r#"{"op":"gateway-status","id":7,"padding":""#);
        text.push_str(&"x".repeat(size - text.len() - 2));
        text.push_str("\"}");
        text
    };
    for size in [1 << 20, MAX - 1, MAX] {
        ws.send(Message::text(frame(size))).await.unwrap();
        let r = recv(&mut ws).await;
        assert_eq!(r["id"], 7);
        assert_eq!(r["ok"], true);
    }
    let text = r#"{"op":"gateway-status","id":"汉🙂"}"#;
    let split = text.find('🙂').unwrap() + 2;
    let (a, b) = text.as_bytes().split_at(split);
    let fragment = |bytes: &[u8], kind, last| {
        Message::Frame(Frame::message(bytes.to_vec(), OpCode::Data(kind), last))
    };
    ws.feed(fragment(a, Data::Text, false)).await.unwrap();
    ws.send(fragment(b, Data::Continue, true)).await.unwrap();
    assert_eq!(recv(&mut ws).await["id"], "汉🙂");
    ws.close(None).await.unwrap();
    for fragmented in [false, true] {
        let mut ws = socket(&base).await;
        let text = frame(MAX + 1);
        let bytes = text.as_bytes();
        let result = if fragmented {
            ws.send(fragment(&bytes[..MAX / 2], Data::Text, false))
                .await
                .unwrap();
            ws.send(fragment(&bytes[MAX / 2..], Data::Continue, true))
                .await
        } else {
            ws.send(Message::text(text)).await
        };
        // A header-only rejection can reset the socket before the write completes.
        if result.is_ok() {
            assert!(matches!(
                timeout(Duration::from_secs(5), ws.next()).await.unwrap(),
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
        }
    }
    host.shutdown();
}

#[tokio::test]
async fn ws_gateway_status_matches_hub_and_respects_shutdown() {
    let d = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(d.path()).unwrap(), "test".into()).unwrap();
    let base = serve(&host).await;
    let url = format!("{}{BASE}/channel", base.replace("http:", "ws:"));
    assert!(
        matches!(tokio_tungstenite::connect_async(url).await, Err(tokio_tungstenite::tungstenite::Error::Http(r)) if r.status()==401)
    );
    let mut ws = socket(&base).await;
    let status = json!({"op":"gateway-status"});
    let expected = host.hub.execute(&status).await.unwrap();
    for id in [
        None,
        Some(json!(null)),
        Some(json!({"a":["汉",1]})),
        Some(json!("s")),
    ] {
        let mut req = status.clone();
        let mut reply = json!({"ok":true,"result":expected});
        if let Some(id) = id {
            req["id"] = id.clone();
            reply["id"] = id;
        }
        ws.send(Message::text(req.to_string())).await.unwrap();
        assert_eq!(recv(&mut ws).await, reply);
    }
    host.hub.shutdown().await.unwrap();
    let error = host.hub.execute(&status).await.unwrap_err();
    assert_eq!(error.code, "disposed");
    assert_eq!(
        ws.request(json!({"op":"gateway-status","id":8})).await,
        json!({"ok":false,"id":8,"error":error})
    );
    host.shutdown();
}

#[tokio::test]
async fn ws_lazy_subscriptions_replace_cancel_and_release_listeners() {
    let d = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(d.path()).unwrap(), "test".into()).unwrap();
    let base = serve(&host).await;
    socket(&base).await.close(None).await.unwrap();
    let key = host
        .hub
        .open(
            json!({"backend":"mock","target":{"kind":"create","cwd":d.path()}}),
            false,
        )
        .await
        .unwrap();
    let actor = host.hub.session(&key).unwrap();
    let detached = || async {
        timeout(Duration::from_secs(3), async {
            while !actor.lock().unwrap().detached() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    };
    let mut ws = socket(&base).await;
    for _ in 0..3 {
        for id in 1..=2 {
            assert_eq!(
                ws.request(json!({"op":"attach","key":key,"id":id})).await["ok"],
                true
            );
            assert!(!actor.lock().unwrap().detached());
        }
        assert_eq!(
            ws.request(json!({"op":"detach","key":key,"id":3})).await["ok"],
            true
        );
        detached().await;
    }
    let linked = ws.request(json!({"op":"link","id":4,"node":"peer"})).await;
    assert_eq!(recv(&mut ws).await[0], "node");
    let feed = format!("{}/s/{key}", linked["result"]["node"].as_str().unwrap());
    for ch in [1, 2, 1] {
        ws.send(Message::text(json!(["open", ch, feed, {}]).to_string()))
            .await
            .unwrap();
        assert_eq!(recv(&mut ws).await[3]["head"], 0);
    }
    host.hub
        .execute(&json!({"op":"submit","key":key,"input":{"text":"并发","clientMessageId":"push"}}))
        .await
        .unwrap();
    let mut positions = [0, 0];
    let mut done = [false, false];
    while !done.iter().all(|&v| v) {
        let v = recv(&mut ws).await;
        let i = v[1].as_u64().unwrap() as usize - 1;
        positions[i] += 1;
        assert_eq!(v[2][0][0], positions[i]);
        done[i] = v[2][0][1]["type"] == "turn.end";
    }
    assert_eq!(positions[0], positions[1]);
    for ch in [1, 2] {
        ws.send(Message::text(json!(["close", ch]).to_string()))
            .await
            .unwrap();
    }
    detached().await;
    assert_eq!(
        ws.request(json!({"op":"attach","key":key,"id":5})).await["ok"],
        true
    );
    drop(ws);
    detached().await;
    host.hub.close(&key).unwrap();
    host.shutdown();
}
