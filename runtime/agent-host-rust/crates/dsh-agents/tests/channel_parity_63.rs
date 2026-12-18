use dsh_agents::{AgentOp, HostHttpService, Hub, PeerContext};
use dsh_types::GatewayDeviceId;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    time::{Duration, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};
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
struct Http(String, reqwest::Client);
#[async_trait::async_trait]
impl Rpc for Http {
    async fn request(&mut self, m: Value) -> Value {
        self.1
            .post(format!("{}{BASE}/command", self.0))
            .bearer_auth("test")
            .json(&m)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}
// Distinguish an empty result, a nullable field, and a missing optional field.
fn assert_contract(op: &str, result: &Value) {
    let schema = match op {
        "link" => "node:s v:n",
        "peer-defaults"
        | "custom-agent-remove"
        | "channel-remove"
        | "detach"
        | "effort"
        | "compact"
        | "init"
        | "goal"
        | "rename"
        | "mcp-reconnect"
        | "mcp-toggle"
        | "question"
        | "room-say"
        | "room-add"
        | "room-assign"
        | "room-seat-mode"
        | "room-answer"
        | "room-stop"
        | "close" => "",
        "list" => "live:a backends:a",
        "settings" => "maxLive:n idleMinutes:n phone:b",
        "custom-agent-add" => "id:s command:s args:a label:s",
        "custom-agents" => "agents:a",
        "api-key-save" | "api-keys" | "api-key-use" | "api-key-remove" => {
            "backend:s active:S keys:a"
        }
        "channel-save" | "channel-use" | "channel-dsh" => "channel:o",
        "channel-models" => "models:a",
        "channels" => "channels:a targets:a",
        "auth" => "auth:s",
        "open" | "attach" => {
            "key:s backendId:s sessionId:s instanceId:s activeTurn:O cost:O cwd:s status:s submissions:a capabilities:o events:a asks:a? model:s? title:s?"
        }
        "sessions" => "sessions:a",
        "preview" | "subagent-history" => "events:a hasEarlier:b",
        "capabilities" => {
            "permissions:b questions:b compact:b init:b context:b tasks:b account:b fork:b rewind:b goals:b subagents:b rename:b subagentHistory:b mcpReconnect:b mcpToggle:b queues:b images:o models:o modes:o effort:o commands:a auth:O"
        }
        "model" => "model:s",
        "mode" => "mode:s",
        "context" => "used:n max:n categories:a",
        "subagent-stop" | "task-stop" => "stopped:b",
        "task-output" => "text:S",
        "account" => "provider:s",
        "commands" => "commands:a",
        "inventory" => "instructions:a skills:a mcp:a",
        "instruction-file" => "path:s text:s",
        "instruction-file-save" => "path:s",
        "put-file" if result.get("upload").is_some() => "upload:s",
        "put-file" => "path:s",
        "submit" => "accepted:b",
        "submission" => "type:s clientMessageId:s placement:s state:s time:n result:o? error:o?",
        "cancel" => "cancelId:s target:o outcome:s stillQueued:a",
        "permission" => "already:s?",
        "ask-answer" => "already:b",
        "handoff" => {
            "v:n scope:s source:o goals:a completed:a decisions:a constraints:a files:a changes:a todo:a verifications:a userLimits:a userMessages:a"
        }
        "room-open" => "room:s",
        "room-file" | "room-made" => "name:s mediaType:s data:s size:n",
        "close-all" => "closed:n",
        _ => panic!("missing response contract for {op}"),
    };
    let object = result
        .as_object()
        .unwrap_or_else(|| panic!("{op}: {result}"));
    let mut count = 0;
    for field in schema.split_whitespace() {
        let (key, ty) = field.split_once(':').unwrap();
        let Some(v) = object.get(key) else {
            assert!(ty.ends_with('?'), "{op}: missing {key} in {result}");
            continue;
        };
        count += 1;
        assert!(
            match ty.trim_end_matches('?') {
                "a" => v.is_array(),
                "b" => v.is_boolean(),
                "n" => v.is_u64(),
                "o" => v.is_object(),
                "O" => v.is_object() || v.is_null(),
                "s" => v.is_string(),
                "S" => v.is_string() || v.is_null(),
                _ => false,
            },
            "{op}.{key} expects {ty}, got {v}"
        );
    }
    assert_eq!(count, object.len(), "{op}: unexpected fields in {result}");
}

async fn matrix(client: &mut impl Rpc, host: &HostHttpService, dir: &Path) {
    let mut seen = HashSet::new();
    let mut id = 0;
    macro_rules! call {
        ($op:literal,$v:expr) => {{
            let mut msg = $v;
            id += 1;
            msg["id"] = id.into();
            msg["op"] = $op.into();
            let mut response = client.request(msg).await;
            assert_eq!(response["id"], id, "{response}");
            assert_eq!(response["ok"], true, "{}: {response}", $op);
            seen.insert($op);
            assert!(response.get("error").is_none(), "{response}");
            assert_contract($op, &response["result"]);
            response["result"].take()
        }};
    }
    let path = dir.join("AGENTS.md");
    std::fs::write(&path, "abc").unwrap();
    let linked = call!("link", json!({"node":"phone"}));
    assert_eq!(linked["v"], 1);
    call!(
        "peer-defaults",
        json!({"defaults":{"mock":{"mode":"default"}}})
    );
    let list = call!("list", json!({"only":["mock"]}));
    assert!(
        list["backends"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "mock")
    );
    call!("settings", json!({"maxLive":8}));
    let custom = call!(
        "custom-agent-add",
        json!({"agent":{"label":"Fixture","command":"fixture","args":[]}})
    );
    assert_eq!(call!("custom-agents", json!({}))["agents"][0], custom);
    call!("custom-agent-remove", json!({"backend":custom["id"]}));
    let p = call!(
        "api-key-save",
        json!({"backend":"codex","name":"demo","key":"fake-test-only","baseUrl":"https://example.invalid"})
    );
    let keyid = &p["keys"][0]["id"];
    assert_eq!(
        call!("api-keys", json!({"backend":"codex"}))["keys"][0]["keyTail"],
        "only"
    );
    call!("api-key-use", json!({"backend":"codex","keyId":keyid}));
    call!("api-key-remove", json!({"backend":"codex","keyId":keyid}));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let endpoint = format!("http://{addr}");
    let models = tokio::spawn(async move {
        axum::serve(
            l,
            axum::Router::new().route(
                "/models",
                axum::routing::get(|| async { axum::Json(json!({"data":[{"id":"mini"}]})) }),
            ),
        )
        .await
        .unwrap()
    });
    let c = call!(
        "channel-save",
        json!({"name":"test","endpoints":{"responses":endpoint},"models":["mini"],"key":"test-only"})
    );
    let cid = &c["channel"]["id"];
    call!(
        "channel-use",
        json!({"channelId":cid,"backend":"codex","on":true})
    );
    call!("channel-dsh", json!({"channelId":cid,"route":"local"}));
    assert_eq!(
        call!("channel-models", json!({"channelId":cid}))["models"][0],
        "mini"
    );
    models.abort();
    assert_eq!(
        call!("channels", json!({}))["channels"][0]["uses"],
        json!(["codex"])
    );
    call!("channel-remove", json!({"channelId":cid}));
    let install = client
        .request(json!({"id":1000,"op":"install","backend":"mock"}))
        .await;
    assert_eq!(install["id"], 1000);
    assert_eq!(install["ok"], false);
    assert!(install.get("result").is_none());
    assert_eq!(install["error"]["code"], "unsupported");
    assert!(install["error"]["message"].is_string());
    seen.insert("install");
    call!("auth", json!({"backend":"mock","action":"status"}));
    let v = call!(
        "open",
        json!({"backend":"mock","target":{"kind":"create","cwd":dir}})
    );
    let key = &v["key"];
    assert!(key.as_str().unwrap().starts_with("mock/"));
    call!("detach", json!({"key":key}));
    assert_eq!(
        call!("attach", json!({"key":key}))["instanceId"],
        v["instanceId"]
    );
    call!("sessions", json!({"backend":"mock"}));
    call!(
        "preview",
        json!({"backend":"mock","sessionId":v["sessionId"]})
    );
    call!("capabilities", json!({"key":key}));
    call!("model", json!({"key":key,"model":"mini"}));
    call!("mode", json!({"key":key,"mode":"default"}));
    call!("effort", json!({"key":key,"effort":"high"}));
    call!("compact", json!({"key":key}));
    call!("init", json!({"key":key}));
    call!("context", json!({"key":key}));
    call!("goal", json!({"key":key,"action":"set","objective":"test"}));
    call!("rename", json!({"key":key,"title":"工作"}));
    call!("subagent-stop", json!({"key":key,"agentId":"a"}));
    call!("subagent-history", json!({"key":key,"agentId":"a"}));
    call!("task-stop", json!({"key":key,"taskId":"t1"}));
    call!("task-output", json!({"key":key,"taskId":"t1"}));
    call!("mcp-reconnect", json!({"key":key,"server":"peers"}));
    call!(
        "mcp-toggle",
        json!({"key":key,"server":"peers","enabled":true})
    );
    call!("account", json!({"key":key}));
    call!("commands", json!({"key":key}));
    call!("inventory", json!({"key":key}));
    assert_eq!(
        call!("instruction-file", json!({"key":key,"path":path}))["text"],
        "abc"
    );
    call!(
        "instruction-file-save",
        json!({"key":key,"path":path,"text":"保存"})
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "保存");
    let first = call!(
        "put-file",
        json!({"key":key,"name":"x.txt","data":"YQ==","more":true})
    );
    let last = call!(
        "put-file",
        json!({"key":key,"name":"x.txt","data":"Yg==","upload":first["upload"]})
    );
    assert_eq!(
        std::fs::read(last["path"].as_str().unwrap()).unwrap(),
        b"ab"
    );
    call!(
        "submit",
        json!({"key":key,"input":{"text":"!hang","clientMessageId":"c1"}})
    );
    assert_eq!(
        call!("submission", json!({"key":key,"clientMessageId":"c1"}))["state"],
        "accepted"
    );
    assert_eq!(
        call!(
            "cancel",
            json!({"key":key,"target":{"instanceId":v["instanceId"],"turnToken":1}})
        )["outcome"],
        "confirmed"
    );
    let unknown=client.request(json!({"op":"submit","id":1001,"key":key,"input":{"text":"!uncertain","clientMessageId":"uncertain"}})).await;
    assert_eq!(unknown["error"]["code"], "submission-unknown");
    assert_eq!(
        call!(
            "submission",
            json!({"key":key,"clientMessageId":"uncertain"})
        )["state"],
        "unknown"
    );
    call!(
        "submit",
        json!({"key":key,"input":{"text":"!permission","clientMessageId":"permission"}})
    );
    let prompts = call!("attach", json!({"key":key}));
    let request = prompts["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "permission.request")
        .unwrap();
    let prompt = &request["request"]["requestId"];
    call!(
        "permission",
        json!({"key":key,"requestId":prompt,"decision":{"kind":"reject"}})
    );
    assert_eq!(
        call!(
            "permission",
            json!({"key":key,"requestId":prompt,"decision":{"kind":"allow-once"}})
        )["already"],
        "reject"
    );
    call!(
        "submit",
        json!({"key":key,"input":{"text":"!question","clientMessageId":"question"}})
    );
    let prompts = call!("attach", json!({"key":key}));
    let question = prompts["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "question.request")
        .unwrap();
    call!(
        "question",
        json!({"key":key,"requestId":question["request"]["requestId"],"answers":null})
    );
    call!("ask-answer", json!({"key":key,"ask":"old"}));
    assert_eq!(
        call!("handoff", json!({"key":key}))["userMessages"][0]["text"],
        "!hang"
    );
    let r = call!("room-open", json!({"agents":[key],"text":"开工","cwd":dir}));
    let room = &r["room"];
    call!(
        "room-say",
        json!({"room":room,"text":"hello","files":[{"name":"n","mediaType":"text/plain","data":"YQ=="}]})
    );
    let file = host.hub.rooms.view(room.as_str().unwrap()).unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["files"].is_array())
        .unwrap()["files"][0]["id"]
        .clone();
    assert_eq!(
        call!("room-file", json!({"room":room,"file":file}))["size"],
        1
    );
    call!("room-add", json!({"room":room,"title":"test"}));
    call!("room-assign", json!({"room":room,"task":"t1","to":key}));
    call!(
        "room-seat-mode",
        json!({"room":room,"seat":key,"mode":"default"})
    );
    let work = |m: Value| {
        let mut args = m;
        args["room"] = room.clone();
        args
    };
    let k = key.as_str().unwrap();
    host.hub
        .rooms
        .work(&host.hub, k, &work(json!({"take":"t1","ask":"which?"})))
        .await
        .unwrap();
    call!("room-answer", json!({"room":room,"task":"t1","text":"yes"}));
    host.hub
        .rooms
        .work(
            &host.hub,
            k,
            &work(json!({"done":"ok","made":["AGENTS.md"]})),
        )
        .await
        .unwrap();
    assert_eq!(
        call!(
            "room-made",
            json!({"room":room,"task":"t1","path":"AGENTS.md"})
        )["size"],
        6
    );
    call!("room-stop", json!({"room":room}));
    call!("close", json!({"key":key}));
    call!("close-all", json!({}));
    assert_eq!(
        seen,
        AgentOp::ALL.into_iter().map(AgentOp::as_str).collect()
    );
    println!("{} distinct routes checked", seen.len());
}
#[tokio::test]
async fn all_carriers() {
    let d = tempfile::tempdir().unwrap();
    let host = HostHttpService::new(Hub::simulation(d.path()).unwrap(), "test".into()).unwrap();
    let url = serve(&host).await;
    let mut client = Http(url.clone(), reqwest::Client::new());
    matrix(&mut client, &host, d.path()).await;
    let mut req = format!("{}{BASE}/channel", url.replace("http:", "ws:"))
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer test".parse().unwrap());
    let (mut tcp, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(recv(&mut tcp).await["op"], "ready");
    matrix(&mut tcp, &host, d.path()).await;
    let (mut virt, _) =
        tokio_tungstenite::client_async(format!("ws://localhost{BASE}/channel"), wire(&host).await)
            .await
            .unwrap();
    assert_eq!(recv(&mut virt).await["op"], "ready");
    matrix(&mut virt, &host, d.path()).await;
}
