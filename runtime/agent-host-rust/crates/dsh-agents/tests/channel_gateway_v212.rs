use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use dsh_agents::channels_v2::ChannelsV2;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

const PROTOS: [&str; 4] = ["anthropic", "openai", "responses", "gemini"];
const KEY: &str = "fixture-only-7890";
struct Mock {
    url: String,
    calls: Arc<Mutex<Vec<(String, HeaderMap, Value)>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort()
    }
}
fn sample(p: &str) -> Value {
    match p {
        "anthropic" => json!({
            "type":"message", "stop_reason":"tool_use",
            "content":[
                {"type":"thinking","thinking":"reflect","signature":"sig"},
                {"type":"text","text":"你好"},
                {"type":"tool_use","id":"call_1","name":"weather","input":{"city":"Paris"}}
            ], "usage":{"input_tokens":11,"output_tokens":7}
        }),
        "openai" => json!({
            "choices":[{"message":{
                "role":"assistant","reasoning_content":"reflect","content":"你好",
                "tool_calls":[{"id":"call_1","type":"function","function":{
                    "name":"weather","arguments":"{\"city\":\"Paris\"}"
                }}]
            }, "finish_reason":"tool_calls"}], "usage":{"prompt_tokens":11,"completion_tokens":7}
        }),
        "responses" => json!({
            "id":"resp_mock","status":"completed", "output":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"reflect"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好"}]},
                {"type":"function_call","call_id":"call_1","name":"weather","arguments":"{\"city\":\"Paris\"}"}
            ], "usage":{"input_tokens":11,"output_tokens":7}
        }),
        _ => json!({
            "candidates":[{"content":{"role":"model","parts":[
                {"thought":true,"text":"reflect"},{"text":"你好"},
                {"functionCall":{"id":"call_1","name":"weather","args":{"city":"Paris"}},"thoughtSignature":"sig"}
            ]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7}
        }),
    }
}
fn frames(p: &str) -> String {
    let v = sample(p);
    let mut events = vec![];
    match p {
        "anthropic" => {
            events.push(json!({"type":"message_start","message":{"usage":{"input_tokens":11}}}));
            for (i, b) in v["content"].as_array().unwrap().iter().enumerate() {
                let mut start = b.clone();
                let delta = match i {
                    0 => {
                        start["thinking"] = "".into();
                        json!({"type":"thinking_delta","thinking":b["thinking"]})
                    }
                    1 => {
                        start["text"] = "".into();
                        json!({"type":"text_delta","text":b["text"]})
                    }
                    _ => {
                        start["input"] = json!({});
                        json!({"type":"input_json_delta","partial_json":b["input"].to_string()})
                    }
                };
                events.extend([
                    json!({"type":"content_block_start","index":i,"content_block":start}),
                    json!({"type":"content_block_delta","index":i,"delta":delta}),
                    json!({"type":"content_block_stop","index":i}),
                ]);
            }
            events.extend([
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
                json!({"type":"message_stop"}),
            ]);
        }
        "openai" => {
            for d in [
                json!({"reasoning_content":"reflect"}),
                json!({"content":"你好"}),
                json!({"tool_calls":[{"index":0,"id":"call_1","function":{"name":"weather","arguments":"{\"city\":"}}]}),
                json!({"tool_calls":[{"index":0,"function":{"arguments":"\"Paris\"}"}}]}),
            ] {
                events.push(json!({"choices":[{"delta":d}]}));
            }
            events.push(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
            events.push(json!({"choices":[],"usage":v["usage"]}));
        }
        "responses" => events.extend([
            json!({"type":"response.created","response":{"id":"resp_mock"}}),
            json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"reflect"}),
            json!({"type":"response.output_text.delta","output_index":1,"delta":"你好"}),
            json!({"type":"response.output_item.added","output_index":2,"item":{
                "type":"function_call","call_id":"call_1","name":"weather","arguments":""
            }}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"city\":\"Paris\"}"}),
            json!({"type":"response.completed","response":v}),
        ]),
        _ => events.push(v),
    }
    let mut out = String::from(": heartbeat\r\n\r\n");
    for e in events {
        if let Some(t) = e["type"].as_str() {
            out.push_str(&format!("event: {t}\r\n"));
        }
        out.push_str(&format!("data: {e}\r\n\r\n"));
    }
    if p == "openai" {
        out.push_str("data: [DONE]\n\n");
    }
    out
}
fn reply(path: &str, v: &Value) -> Response {
    if path.starts_with("/escaped-error") {
        return (StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"demo\u002dkey","detail":[{"demo-key":"demo\u002Dkey"}]},"ok":false}"#).into_response();
    }
    if path.starts_with("/echo-fixture") {
        let content = format!("{KEY} {SPECIAL}");
        let body = json!({"choices":[{"delta":{"content":content}}]});
        if path.starts_with("/echo-fixture/error") {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error":{"message":content}})),
            )
                .into_response();
        }
        if v["stream"] == true {
            return (
                [("content-type", "text/event-stream")],
                format!("data: {body}\n\ndata: [DONE]\n\n"),
            )
                .into_response();
        }
        return axum::Json(body).into_response();
    }
    if path.starts_with("/down") {
        return (StatusCode::BAD_GATEWAY, "down").into_response();
    }
    if path.starts_with("/quota") {
        let error = json!({"error":{"code":"insufficient_quota","message":"try later"}});
        return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
    }
    if path.starts_with("/error") {
        let error = json!({"error":{"type":"invalid_request_error","message":format!("bad request {KEY}")}});
        return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
    }
    if path.ends_with("/models") {
        if path.starts_with("/chatonly") {
            return StatusCode::NOT_FOUND.into_response();
        }
        let models = json!({"models":[{"name":"models/b"}, "a", "a",
            {"name":"embed","supportedGenerationMethods":["embedContent"]}]});
        return axum::Json(models).into_response();
    }
    let proto = if path.ends_with("/messages") {
        "anthropic"
    } else if path.ends_with("/responses") {
        "responses"
    } else if path.ends_with("/chat/completions") {
        "openai"
    } else if path.contains("GenerateContent") || path.contains("generateContent") {
        "gemini"
    } else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if v["stream"] != true && !path.contains("streamGenerateContent") {
        return axum::Json(sample(proto)).into_response();
    }
    let hold = path.starts_with("/hold");
    let data = if path.starts_with("/done-only") {
        "data: [DONE]\n\n".to_owned()
    } else if path.starts_with("/sse-error") {
        format!("event: error\ndata: {{\"error\":{{\"message\":\"overloaded {KEY}\"}}}}\n\n")
    } else if hold {
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n".to_owned()
    } else {
        frames(proto)
    };
    let stream = async_stream::stream! {
        for chunk in data.as_bytes().chunks(13) {
            yield Ok::<_,std::io::Error>(Bytes::copy_from_slice(chunk));
            tokio::task::yield_now().await;
        }
        if hold { std::future::pending::<()>().await; }
    };
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

impl Mock {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let app = Router::new().fallback(move |u: Uri, h: HeaderMap, b: Bytes| {
            let log = log.clone();
            async move {
                let v = if b.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&b).unwrap()
                };
                log.lock().unwrap().push((u.to_string(), h, v.clone()));
                let mut response = reply(u.path(), &v);
                response
                    .headers_mut()
                    .insert("x-request-id", "mock-1".parse().unwrap());
                response
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, calls, task }
    }
}
fn draft(name: &str, p: &str, url: &str) -> Value {
    json!({
        "name":name,"key":KEY,"transport":"gateway","endpoints":{(p):url},
        "models":["mapped"],"modelSlots":{"opus":"mapped","default":"other"},
        "authHeader":"x-api-key","headers":{"X-Test":"yes"},"extraEnv":{"CUSTOM":"value"}
    })
}
fn activate(c: &mut ChannelsV2, v: Value) -> (String, String, String) {
    let id = c.save_channel(v).unwrap()["channel"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    c.use_channel(Some(&id), "claude", None, false).unwrap();
    let env = c.env_for_backend("claude").unwrap();
    (
        id,
        env["ANTHROPIC_BASE_URL"].clone(),
        env["ANTHROPIC_API_KEY"].clone(),
    )
}
fn request(p: &str, stream: bool) -> (String, Value) {
    let (path, mut v) = match p {
        "anthropic" => (
            "v1/messages",
            json!({"system":"system-x","messages":[{"role":"user","content":[{"type":"text","text":"question"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"YQ=="}}]}],"tools":[{"name":"weather","input_schema":{"type":"object"}}]}),
        ),
        "openai" => (
            "v1/chat/completions",
            json!({"messages":[{"role":"system","content":"system-x"},{"role":"user","content":[{"type":"text","text":"question"},{"type":"image_url","image_url":{"url":"data:image/png;base64,YQ=="}}]}],"tools":[{"type":"function","function":{"name":"weather","parameters":{"type":"object"}}}]}),
        ),
        "responses" => (
            "v1/responses",
            json!({"instructions":"system-x","input":[{"role":"user","content":[{"type":"input_text","text":"question"},{"type":"input_image","image_url":"data:image/png;base64,YQ=="}]}],"tools":[{"type":"function","name":"weather"}]}),
        ),
        _ => (
            if stream {
                "v1beta/models/claude-opus-test:streamGenerateContent?alt=sse"
            } else {
                "v1beta/models/claude-opus-test:generateContent"
            },
            json!({"systemInstruction":{"parts":[{"text":"system-x"}]},
"contents":[{"role":"user","parts":[{"text":"question"},{"inlineData":{"mimeType":"image/png","data":"YQ=="}}]}],"tools":[{"functionDeclarations":[{"name":"weather"}]}]}),
        ),
    };
    if p != "gemini" {
        v["model"] = "claude-opus-test".into();
        v["stream"] = stream.into();
    }
    (path.into(), v)
}
async fn post(root: &str, key: &str, p: &str, stream: bool) -> reqwest::Response {
    let (path, v) = request(p, stream);
    reqwest::Client::new()
        .post(format!("{root}/{path}"))
        .bearer_auth(key)
        .json(&v)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .unwrap()
}
#[tokio::test]
async fn protocol_matrix() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    for up in PROTOS {
        let (_, root, key) = activate(&mut c, draft(up, up, &m.url));
        for down in PROTOS {
            for streaming in [false, true] {
                let res = post(&root, &key, down, streaming).await;
                if up == down {
                    assert_eq!(res.headers()["x-request-id"], "mock-1");
                }
                let status = res.status();
                let body = res.text().await.unwrap();
                assert_eq!(status, 200, "{down}->{up}: {body}");
                let calls = m.calls.lock().unwrap();
                let (path, h, v) = calls.last().unwrap();
                assert_eq!(h["x-api-key"], KEY);
                assert_eq!(h["x-test"], "yes");
                if up == "gemini" {
                    assert!(path.contains("/models/mapped:"));
                } else {
                    assert_eq!(v["model"], "mapped");
                }
                for part in ["system-x", "question", "YQ==", "weather"] {
                    assert!(v.to_string().contains(part), "{down}->{up}: {v}");
                }
                for part in ["你好", "reflect", "weather", "Paris", "call_1", "11", "7"] {
                    assert!(
                        body.contains(part),
                        "{down}->{up} {streaming} missing {part}: {body}"
                    );
                }
                if streaming {
                    if down == up {
                        assert_eq!(body, frames(up));
                    }
                    let end = match down {
                        "openai" => "[DONE]",
                        "responses" => "response.completed",
                        "anthropic" => "message_stop",
                        _ => "finishReason",
                    };
                    assert!(body.contains(end), "{body}");
                    let frames = dsh_agents::gateway_translate::SseParser::default()
                        .push(body.as_bytes())
                        .unwrap();
                    if down == "openai" {
                        let frame = &frames[frames.len() - 2].1;
                        let usage: Value = serde_json::from_str(frame).unwrap();
                        assert_eq!(usage["choices"], json!([]));
                        assert_eq!(usage["usage"]["completion_tokens"], 7);
                    }
                    if down == "anthropic" && up != down {
                        let start: Value = serde_json::from_str(&frames[0].1).unwrap();
                        assert_eq!(start["message"]["usage"]["output_tokens"], 0);
                    }
                } else {
                    let b: Value = serde_json::from_str(&body).unwrap();
                    match down {
                        "anthropic" => assert_eq!(b["stop_reason"], "tool_use"),
                        "openai" => assert_eq!(b["choices"][0]["finish_reason"], "tool_calls"),
                        "responses" => assert_eq!(b["output"][2]["type"], "function_call"),
                        _ => assert_eq!(b["candidates"][0]["finishReason"], "STOP"),
                    }
                }
            }
        }
    }
    assert_eq!(m.calls.lock().unwrap().len(), 32);
}
#[tokio::test]
async fn lifecycle_probe_and_fallback() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    assert_eq!(
        c.gateway_status(),
        json!({"running":false,"host":"127.0.0.1","port":0,"routes":[]})
    );
    let backup = c.save_channel(draft("Backup", "openai", &m.url)).unwrap()["channel"].clone();
    let mut d = draft("First", "openai", &format!("{}/down", m.url));
    d["fallbackIds"] = json!([backup["id"], backup["id"]]);
    let (id, root, key) = activate(&mut c, d);
    assert_ne!(key, KEY);
    let all = c.channels().unwrap();
    assert_eq!(all["channels"][1]["keyTail"], "7890");
    assert!(!all.to_string().contains(KEY));
    assert_eq!(all["targets"][0]["active"], id);
    assert_eq!(all["channels"][1]["uses"], json!(["claude"]));
    assert_eq!(post(&root, "wrong", "anthropic", false).await.status(), 401);
    assert_eq!(post(&root, &key, "anthropic", false).await.status(), 200);
    assert_eq!(m.calls.lock().unwrap().len(), 2);
    let stats = c.gateway_status();
    assert_eq!(stats["routes"][0]["failovers"], 1);
    assert_eq!(stats["routes"][0]["requests"], 1);
    assert_eq!(stats["routes"][0]["upstreamProtocol"], "openai");
    assert_eq!(stats["routes"][0]["channelId"], backup["id"]);
    let port = stats["port"].as_u64().unwrap() as u16;
    assert_eq!(
        c.channel_models(json!({"channelId":backup["id"],"endpoints":{}}))
            .await
            .unwrap(),
        json!({"models":["a","b"]})
    );
    let probe = c
        .test_channel(json!({"channelId":backup["id"]}))
        .await
        .unwrap();
    assert_eq!(probe["modelCount"], 2);
    assert_eq!(probe["method"], "models");
    assert_eq!(probe["ok"], true);
    assert_eq!(m.calls.lock().unwrap().last().unwrap().1["x-test"], "yes");
    let probe = c
        .test_channel(json!({
            "protocol":"openai", "baseUrl":format!("{}/chatonly",m.url), "model":"foo",
            "key":KEY, "authHeader":"x-goog-api-key", "headers":{"X-Probe":"ok"}
        }))
        .await
        .unwrap();

    assert_eq!(probe["method"], "chat");
    assert_eq!(probe["status"], 200);
    {
        let calls = m.calls.lock().unwrap();
        let (_, headers, body) = calls.last().unwrap();
        assert_eq!(headers["x-goog-api-key"], KEY);
        assert_eq!(headers["x-probe"], "ok");
        assert_eq!(body["model"], "foo");
    }
    c.shutdown().await;
    assert!(TcpListener::bind(("127.0.0.1", port)).await.is_ok());
    drop(c);
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let env = c.env_for_backend("claude").unwrap();
    assert_ne!(env["ANTHROPIC_API_KEY"], key);
    assert_eq!(env["CUSTOM"], "value");
    assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "mapped");
    assert_eq!(
        c.remove_channel(backup["id"].as_str().unwrap()).unwrap(),
        json!({})
    );
    assert!(
        c.channels().unwrap()["channels"][0]
            .get("fallbackIds")
            .is_none()
    );
    let off = c.use_channel(None, "claude", None, false).unwrap();
    assert!(off.get("channel").is_none());
    assert!(off["targets"][0]["active"].is_null());
    assert_eq!(off["closedLive"], 0);
    assert!(c.env_for_backend("claude").unwrap().is_empty());
    c.remove_channel(&id).unwrap();
    assert_eq!(
        ChannelsV2::open(dir.path()).unwrap().channels().unwrap()["channels"],
        json!([])
    );
}
#[tokio::test]
async fn live_and_isolation() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let (id, root, key) = activate(&mut c, draft("first", "openai", &m.url));
    c.use_channel(Some(&id), "codex", None, false).unwrap();
    let codex = c.env_for_backend("codex").unwrap();
    assert_eq!(
        post(&root, &codex["OPENAI_API_KEY"], "openai", false)
            .await
            .status(),
        401
    );
    c.set_live("claude", 2, 2);
    let second = c.save_channel(draft("second", "gemini", &m.url)).unwrap();
    let out = c
        .use_channel(second["channel"]["id"].as_str(), "claude", None, false)
        .unwrap();
    assert_eq!(out["hotSwitched"], true);
    assert_eq!(post(&root, &key, "anthropic", false).await.status(), 200);
    assert!(
        m.calls
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .0
            .contains("generateContent")
    );
    let out = c.use_channel(None, "claude", None, false).unwrap();
    assert_eq!(out["restartRequired"], true);
    assert_eq!(post(&root, &key, "anthropic", false).await.status(), 200);
    c.set_live("claude", 0, 0);
    assert!(
        !post(&root, &key, "anthropic", false)
            .await
            .status()
            .is_success()
    );
}
#[tokio::test]
async fn errors_and_validation() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    for (field, value) in [
        ("headers", json!({"a":"bad\n"})),
        ("extraEnv", json!({"1x":"y"})),
        ("modelSlots", json!({"wrong":"y"})),
        ("authHeader", json!("wrong")),
        ("transport", json!("other")),
        ("endpoints", json!({"openai":"http://example.com"})),
        ("key", json!("two words")),
    ] {
        let mut d = draft("test", "openai", &m.url);
        d[field] = value;
        assert!(c.save_channel(d).is_err(), "{field}");
    }
    let (_, root, key) = activate(
        &mut c,
        draft("invalid", "openai", &format!("{}/error", m.url)),
    );
    let r = post(&root, &key, "anthropic", false).await;
    assert_eq!(r.status(), 400);
    let b = r.json::<Value>().await.unwrap();
    assert_eq!(b["type"], "error");
    assert!(!b.to_string().contains(KEY));
    let (_, root, key) = activate(
        &mut c,
        draft("streamerr", "openai", &format!("{}/sse-error", m.url)),
    );
    let b = post(&root, &key, "anthropic", true)
        .await
        .text()
        .await
        .unwrap();
    assert!(
        b.contains("event: error") && b.contains("overloaded") && !b.contains(KEY),
        "{b}"
    );
}

#[test]
fn fragmented_parallel_tools_are_sequential_anthropic_blocks() {
    use dsh_agents::gateway_translate::{Protocol::*, SseParser, StreamTranslator};
    let mut x = StreamTranslator::new(OpenAi, Anthropic, "demo");
    let mut wire = String::new();
    for d in [
        json!({"reasoning_content":"思考"}),
        json!({"content":"hi"}),
        json!({"tool_calls":[{"index":0,"id":"c1","function":{"name":"one","arguments":"{\"a\":"}},{"index":1,"id":"c2","function":{"name":"two","arguments":"{\"b\":"}}]}),
        json!({"tool_calls":[{"index":0,"function":{"arguments":"1}"}},{"index":1,"function":{"arguments":"2}"}}]}),
    ] {
        let frame = format!("data: {}\r\n\r\n", json!({"choices":[{"delta":d}]}));
        for b in frame.as_bytes() {
            wire += &x.push(&[*b]).unwrap()
        }
    }
    wire += &x.finish().unwrap();
    let mut current = None;
    let mut calls = [String::new(), String::new()];
    for (event, data) in SseParser::default().push(wire.as_bytes()).unwrap() {
        let v: Value = serde_json::from_str(&data).unwrap();
        let i = v["index"].as_u64();
        match event.as_str() {
            "content_block_start" => {
                assert_eq!(current, None);
                current = i
            }
            "content_block_delta" => {
                assert_eq!(current, i);
                if let Some(t) = v["delta"]["partial_json"].as_str() {
                    calls[i.unwrap() as usize - 2] += t
                }
            }
            "content_block_stop" => assert_eq!(current.take(), i),
            _ => (),
        }
    }
    assert_eq!(current, None);
    assert_eq!(calls, [r#"{"a":1}"#, r#"{"b":2}"#]);
}
#[tokio::test]
async fn responses_history_and_gemini_tool_result() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let (_, root, key) = activate(&mut c, draft("gem", "gemini", &m.url));
    for streaming in [false, true] {
        let r = post(&root, &key, "responses", streaming).await;
        let body = r.text().await.unwrap();
        let reply: Value = if streaming {
            let (_, frame) = dsh_agents::gateway_translate::SseParser::default()
                .push(body.as_bytes())
                .unwrap()
                .into_iter()
                .find(|(kind, _)| kind == "response.completed")
                .unwrap();
            serde_json::from_str::<Value>(&frame).unwrap()["response"].clone()
        } else {
            serde_json::from_str(&body).unwrap()
        };
        let r = reqwest::Client::new()
            .post(format!("{root}/v1/responses"))
            .bearer_auth(&key)
            .json(&json!({
                "previous_response_id":reply["id"],
                "input":[{"type":"function_call_output","call_id":"call_1","output":"sunny"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let log = m.calls.lock().unwrap();
        let request = &log.last().unwrap().2;
        assert_eq!(request["systemInstruction"]["parts"][0]["text"], "system-x");
        let contents = &request["contents"];
        let parts = contents[1]["parts"].as_array().unwrap();
        let tc = parts
            .iter()
            .find(|p| p.get("functionCall").is_some())
            .unwrap();
        assert_eq!(tc["thoughtSignature"], "sig");
        let result = &contents[2]["parts"][0]["functionResponse"];
        assert_eq!(result["name"], "weather");
        assert_eq!(result["response"]["result"], "sunny");
    }
    let r = reqwest::Client::new()
        .post(format!("{root}/responses"))
        .bearer_auth(&key)
        .json(&json!({"previous_response_id":"missing","input":"ask"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        r.json::<Value>().await.unwrap()["error"]["code"],
        "previous_response_not_found"
    );
}
#[tokio::test]
async fn direct_pi_acp_and_restart_contract() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let mut d = draft("Direct", "anthropic", "https://direct.example/");
    d["transport"] = "direct".into();
    d["note"] = " note ".into();
    d["piProvider"] = "anthropic".into();
    let saved = c.dispatch("channel-save", d.clone()).await.unwrap();
    let id = saved["channel"]["id"].as_str().unwrap();
    assert!(saved["channel"].get("transport").is_none());
    assert_eq!(saved["channel"]["note"], "note");
    assert_eq!(
        c.use_channel(Some(id), "codex", None, false)
            .unwrap_err()
            .code,
        "channel-unfit"
    );
    d["channelId"] = id.into();
    d.as_object_mut().unwrap().remove("key");
    d["models"] = json!(["z", "z"]);
    let saved = c.save_channel(d).unwrap();
    assert_eq!(saved["channel"]["models"], json!(["z"]));
    assert_eq!(saved["channel"]["keyTail"], "7890");
    let use_params = json!({"backend":"claude","channelId":id});
    c.dispatch("channel-use", use_params).await.unwrap();
    let env = c.env_for_backend("claude").unwrap();
    assert_eq!(env["ANTHROPIC_API_KEY"], KEY);
    assert_eq!(env["ANTHROPIC_CUSTOM_HEADERS"], "X-Test: yes");
    assert_eq!(env["ANTHROPIC_BASE_URL"], "https://direct.example");
    assert_eq!(c.gateway_status()["running"], false);
    c.set_live("claude", 2, 0);
    let mut result = c
        .dispatch(
            "channel-use",
            json!({"backend":"claude","channelId":null,"restartLive":true}),
        )
        .await
        .unwrap();
    assert_eq!(result["restartRequired"], true);
    c.finish_restart("claude", &mut result, 2);
    assert_eq!(result["closedLive"], 2);
    assert_eq!(result["targets"][0]["liveCount"], 0);
    assert_eq!(result["restartRequired"], false);
    for bad in [
        json!({"channelId":null,"on":true}),
        json!({"channelId":id,"on":null}),
        json!({"channelId":id,"restartLive":1}),
        json!({}),
    ] {
        let mut v = bad;
        v["backend"] = "claude".into();
        assert_eq!(
            c.dispatch("channel-use", v).await.unwrap_err().code,
            "bad-request"
        )
    }
    let m = Mock::start().await;
    for name in ["first", "second"] {
        let ch = c.save_channel(draft(name, "openai", &m.url)).unwrap();
        c.use_channel(ch["channel"]["id"].as_str(), "acp:pi", None, false)
            .unwrap();
    }
    let pi = c.env_for_backend("acp:pi").unwrap();
    let cfg = std::fs::read_to_string(
        std::path::Path::new(&pi["PI_CODING_AGENT_DIR"]).join("models.json"),
    )
    .unwrap();
    assert!(!cfg.contains(KEY));
    let cfg: Value = serde_json::from_str(&cfg).unwrap();
    let providers = &cfg["providers"];
    assert_eq!(providers.as_object().unwrap().len(), 2);
    assert_ne!(
        pi["DSH_GO_PI_FIRST_API_KEY"],
        pi["DSH_GO_PI_SECOND_API_KEY"]
    );
    let url = providers["dsh-go-first"]["baseUrl"]
        .as_str()
        .unwrap()
        .trim_end_matches("/v1");
    assert_eq!(
        post(url, &pi["DSH_GO_PI_FIRST_API_KEY"], "openai", false)
            .await
            .status(),
        200
    );
    assert_eq!(
        post(url, &pi["DSH_GO_PI_SECOND_API_KEY"], "openai", false)
            .await
            .status(),
        401
    );
    for backend in ["acp:opencode", "acp:qwen", "acp:agy", "acp:gemini"] {
        c.use_channel(Some("first"), backend, None, false).unwrap();
        let env = c.env_for_backend(backend).unwrap();
        assert_eq!(env["CUSTOM"], "value");
        assert!(!env.values().any(|v| v == KEY));
    }
}
#[tokio::test]
async fn early_sse_failover_models_and_count() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let backup = c.save_channel(draft("ok", "gemini", &m.url)).unwrap();
    let mut d = draft("busy", "openai", &format!("{}/sse-error", m.url));
    d["fallbackIds"] = json!([backup["channel"]["id"]]);
    let (_, root, key) = activate(&mut c, d);
    let r = post(&root, &key, "anthropic", true)
        .await
        .text()
        .await
        .unwrap();
    assert!(r.contains("message_stop") && !r.contains("overloaded"));
    assert_eq!(c.gateway_status()["routes"][0]["failovers"], 1);
    let client = reqwest::Client::new();
    let list = client
        .get(format!("{root}/v1/models"))
        .header("x-api-key", &key)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(list["data"][0]["id"], "a");
    let count = client
        .post(format!("{root}/messages/count_tokens"))
        .header("x-goog-api-key", &key)
        .json(&json!({"messages":[{"role":"user","content":"test"}]}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(count["input_tokens"].as_u64().unwrap() > 0);
    let port = c.gateway_status()["port"].as_u64().unwrap() as u16;
    drop(c);
    tokio::task::yield_now().await;
    assert!(TcpListener::bind(("127.0.0.1", port)).await.is_ok());
}

#[tokio::test]
async fn streams_before_eof_and_shutdown_releases_held_connection() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let (id, root, key) = activate(&mut c, draft("held", "openai", &format!("{}/hold", m.url)));
    let mut r = post(&root, &key, "anthropic", true).await;
    let mut data = Vec::new();
    while !String::from_utf8_lossy(&data).contains("hello") {
        data.extend_from_slice(&r.chunk().await.unwrap().unwrap());
    }
    let status = c.gateway_status();
    c.use_channel(Some(&id), "codex", None, false).unwrap();
    assert_eq!(status, c.gateway_status());
    tokio::time::timeout(Duration::from_secs(2), c.shutdown())
        .await
        .unwrap();
    assert!(r.chunk().await.unwrap().is_none());
    let port = status["port"].as_u64().unwrap() as u16;
    assert!(TcpListener::bind(("127.0.0.1", port)).await.is_ok());
}

#[tokio::test]
async fn ordered_chain_uses_error_code_and_preserves_request_errors() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    c.save_channel(draft("quota", "openai", &format!("{}/quota", m.url)))
        .unwrap();
    c.save_channel(draft("available", "responses", &m.url))
        .unwrap();
    let mut d = draft("primary", "anthropic", &format!("{}/down", m.url));
    d["fallbackIds"] = json!(["quota", "available"]);
    let (_, root, key) = activate(&mut c, d);
    assert_eq!(post(&root, &key, "anthropic", false).await.status(), 200);
    let paths: Vec<_> = m
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.0.clone())
        .collect();
    assert_eq!(
        paths,
        ["/down/v1/messages", "/quota/chat/completions", "/responses"]
    );
    assert_eq!(c.gateway_status()["routes"][0]["failovers"], 2);
    let mut d = draft("invalid", "anthropic", &format!("{}/error", m.url));
    d["fallbackIds"] = json!(["available"]);
    let (_, root, key) = activate(&mut c, d);
    let r = post(&root, &key, "anthropic", false).await;
    assert_eq!(r.status(), 400);
    assert_eq!(m.calls.lock().unwrap().len(), 4);
    assert!(!r.text().await.unwrap().contains(KEY));
}

#[test]
fn codex_stream_closes_each_text_item_before_next_and_counts_delayed_usage() {
    use dsh_agents::gateway_translate::{Protocol::*, SseParser, StreamTranslator};
    let mut translator = StreamTranslator::new(OpenAi, Responses, "codex");
    let mut wire = String::new();
    for bytes in frames("openai").as_bytes().chunks(5) {
        wire += &translator.push(bytes).unwrap();
    }
    wire += &translator.finish().unwrap();
    let events = SseParser::default().push(wire.as_bytes()).unwrap();
    let mut kinds = vec![];
    for (i, (kind, payload)) in events.iter().enumerate() {
        let value: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(value["type"], *kind);
        assert_eq!(value["sequence_number"], i);
        kinds.push(kind.strip_prefix("response.").unwrap());
    }
    assert_eq!(
        kinds,
        [
            "created",
            "in_progress",
            "output_item.added",
            "reasoning_summary_part.added",
            "reasoning_summary_text.delta",
            "reasoning_summary_text.done",
            "reasoning_summary_part.done",
            "output_item.done",
            "output_item.added",
            "content_part.added",
            "output_text.delta",
            "output_text.done",
            "content_part.done",
            "output_item.done",
            "output_item.added",
            "function_call_arguments.delta",
            "function_call_arguments.delta",
            "function_call_arguments.done",
            "output_item.done",
            "completed"
        ]
    );
    let done: Value = serde_json::from_str(&events[17].1).unwrap();
    assert_eq!(done["call_id"], "call_1");
    assert_eq!(done["name"], "weather");
    let last: Value = serde_json::from_str(&events.last().unwrap().1).unwrap();
    assert_eq!(last["response"]["usage"]["total_tokens"], 18);
}

#[test]
fn mixed_tool_results_and_reasoning_do_not_replay_foreign_signatures() {
    use dsh_agents::gateway_translate::{Protocol::*, translate_request};
    let input = json!({
        "messages":[
            {"role":"user","content":"weather?"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"internal","signature":"private-signature"},
                {"type":"tool_use","id":"one","name":"weather","input":{}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"one","content":"offline","is_error":true},
                {"type":"text","text":"try another city"}
            ]}
        ],
        "thinking":{"type":"enabled","budget_tokens":16384},
        "tools":[{"name":"weather","input_schema":{"type":"object"}},
                 {"type":"web_search_20250305","name":"web_search"}],
        "tool_choice":{"type":"any","disable_parallel_tool_use":true}
    });
    for p in [OpenAi, Responses, Gemini] {
        let out = translate_request(Anthropic, p, &input, "test", true).unwrap();
        assert!(!out.to_string().contains("private-signature"));
        assert!(!out.to_string().contains("web_search"));
        match p {
            OpenAi => {
                assert_eq!(out["messages"][2]["content"], "[Error] offline");
                assert_eq!(out["messages"][3]["content"], "try another city");
                assert!(out.get("reasoning_effort").is_none());
                assert_eq!(out["parallel_tool_calls"], false);
            }
            Responses => assert_eq!(out["reasoning"]["effort"], "high"),
            Gemini => {
                let tool = &out["contents"][2]["parts"][0]["functionResponse"];
                assert_eq!(tool["name"], "weather");
                assert_eq!(tool["response"]["error"], "offline");
                assert_eq!(
                    out["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                    16384
                );
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn done_only_is_empty_and_fails_over_for_all_protocols()
-> Result<(), Box<dyn std::error::Error>> {
    let m = Mock::start().await;
    for upstream in PROTOS {
        for client in PROTOS {
            let dir = tempfile::tempdir()?;
            let mut c = ChannelsV2::open(dir.path())?;
            let mut d = draft("empty", upstream, &format!("{}/done-only", m.url));
            let (id, root, key) = activate(&mut c, d.clone());
            let error = post(&root, &key, client, true).await.text().await?;
            assert!(error.contains("empty_stream"), "{upstream}: {error}");
            let backup = c.save_channel(draft("backup", upstream, &m.url))?;
            d["channelId"] = id.into();
            d["fallbackIds"] = json!([backup["channel"]["id"]]);
            c.save_channel(d)?;
            let r = post(&root, &key, client, true).await.text().await?;
            assert!(r.contains("你好"), "{upstream}: {r}");
            assert_eq!(c.gateway_status()["routes"][0]["failovers"], 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn active_channel_summary_survives_restart_and_deactivation()
-> Result<(), Box<dyn std::error::Error>> {
    use dsh_agents::hub::Hub;
    let dir = tempfile::tempdir()?;
    let hub = Hub::simulation(dir.path())?;
    let mut d = draft("custom", "openai", "https://example.org:8443/v1");
    d["op"] = "channel-save".into();
    let saved = hub.execute(&d).await?;
    let id = &saved["channel"]["id"];
    hub.execute(&json!({"op":"channel-use","backend":"claude","channelId":id}))
        .await?;
    let list = json!({"op":"list","only":[],"wsl":false});
    let summary = |v: Value| {
        v["backends"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "claude")
            .unwrap()
            .get("activeChannel")
            .unwrap()
            .clone()
    };
    let expected = json!({"id":id,"name":"custom","transport":"gateway","protocol":"openai","host":"example.org:8443"});
    assert_eq!(summary(hub.execute(&list).await?), expected);
    let host = dsh_agents::HostHttpService::new(hub.clone(), "fixture".into())?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!(
        "http://{}/dsh-go/v1/agent-backends?only=%5B%5D&wsl=0",
        listener.local_addr()?
    );
    let service = host.clone();
    let server = tokio::spawn(async move { service.serve(listener).await });
    let body = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(url)
        .bearer_auth("fixture")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!body.contains(KEY));
    assert_eq!(summary(serde_json::from_str(&body)?), expected);
    host.shutdown();
    server.await??;
    drop(host);
    drop(hub);
    let hub = Hub::simulation(dir.path())?;
    assert_eq!(summary(hub.execute(&list).await?), expected);
    hub.execute(&json!({"op":"channel-use","backend":"claude","channelId":null}))
        .await?;
    assert_eq!(summary(hub.execute(&list).await?), Value::Null);
    Ok(())
}

#[test]
fn sse_data_preserves_empty_lines_crlf_and_split_utf8() {
    use dsh_agents::gateway_translate::SseParser;
    let mut parser = SseParser::default();
    let input = concat!(
        "event: one\r\ndata: 汉🙂\r\n\r\nevent: unused\n\n",
        "data:\n\ndata:\ndata:  second\ndata:third\ndata:\n\n"
    );
    let frames = input
        .bytes()
        .flat_map(|b| parser.push(&[b]).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        frames,
        [
            ("one".into(), "汉🙂".into()),
            ("".into(), "".into()),
            ("".into(), "\n second\nthird\n".into())
        ]
    );
}

#[test]
fn exact_text_delta_matrix() {
    use dsh_agents::gateway_translate::{
        Protocol::{self, *},
        SseParser, StreamTranslator,
    };
    let text = "\"\\\r\n\t\u{0001}汉🙂";
    let model = "m\"\\\n";
    for from in Protocol::ALL {
        let payload = match from {
            Anthropic => {
                json!({"index":0,"delta":{"type":"text_delta","text":text},"type":"content_block_delta"})
            }
            OpenAi => json!({"choices":[{"delta":{"content":text}}]}),
            Responses => json!({"type":"response.output_text.delta","delta":text}),
            Gemini => json!({"candidates":[{"content":{"parts":[{"text":text}]}}]}),
        };
        let input = format!("data: {payload}\n\n");
        for to in Protocol::ALL {
            let mut t = StreamTranslator::new(from, to, model);
            let start = t.push(input.as_bytes()).unwrap();
            let wire = t.push(input.repeat(2).as_bytes()).unwrap();
            if from == to {
                assert_eq!(start, input);
                assert_eq!(wire, input.repeat(2));
                continue;
            }
            let first: Vec<Value> = SseParser::default()
                .push(start.as_bytes())
                .unwrap()
                .iter()
                .map(|(_, s)| serde_json::from_str(s).unwrap())
                .collect();
            let mut expected = String::new();
            for seq in 5..7 {
                let body = match to {
                    Anthropic => {
                        json!({"index":0,"delta":{"type":"text_delta","text":text},"type":"content_block_delta"})
                    }
                    OpenAi => {
                        json!({"id":first[0]["id"],"created":first[0]["created"],"object":"chat.completion.chunk","model":model,"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]})
                    }
                    Responses => {
                        json!({"item_id":first[2]["item"]["id"],"output_index":0,"delta":text,"content_index":0,"sequence_number":seq,"type":"response.output_text.delta"})
                    }
                    Gemini => {
                        json!({"modelVersion":model,"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":text}]}}]})
                    }
                };
                if let Some(kind) = body["type"].as_str() {
                    expected += &format!("event: {kind}\n");
                }
                expected += &format!("data: {body}\n\n");
            }
            assert_eq!(wire, expected, "{from:?} -> {to:?}");
        }
    }
}

const SPECIAL: &str = "fixture-\"second\\key";

#[tokio::test]
async fn route_masks_primary_and_fallback_in_body_error_and_stream() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let mut backup = draft("backup", "openai", &m.url);
    backup["key"] = SPECIAL.into();
    let saved = c.save_channel(backup).unwrap();
    let mut channel = None;
    for (suffix, stream) in [("", false), ("", true), ("/error", false)] {
        let mut primary = draft(
            "primary",
            "openai",
            &format!("{}/echo-fixture{suffix}", m.url),
        );
        primary["fallbackIds"] = json!([saved["channel"]["id"]]);
        if let Some(id) = channel {
            primary["channelId"] = Value::String(id);
        }
        let (id, root, key) = activate(&mut c, primary);
        channel = Some(id);
        let response = post(&root, &key, "openai", stream).await;
        assert_eq!(response.status(), if suffix.is_empty() { 200 } else { 400 });
        let body = response.text().await.unwrap();
        assert!(body.contains("[REDACTED] [REDACTED]"));
        assert!(!body.contains(KEY) && !body.contains("second"));
    }
    c.shutdown().await;
}

#[tokio::test]
async fn same_protocol_error_scrubs_the_entire_raw_body() {
    let m = Mock::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut c = ChannelsV2::open(dir.path()).unwrap();
    let mut primary = draft("primary", "openai", &format!("{}/escaped-error", m.url));
    primary["key"] = "demo-key".into();
    let (_, root, key) = activate(&mut c, primary);
    let response = post(&root, &key, "openai", false).await;
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"error":{"message":"[REDACTED]","detail":[{"[REDACTED]":"[REDACTED]"}]},"ok":false})
    );
    c.shutdown().await;
}

#[tokio::test]
async fn saved_short_key_is_not_returned_as_its_own_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut channels = ChannelsV2::open(dir.path()).unwrap();
    for key in ["x", "abc", "true"] {
        let mut channel = draft(key, "openai", "https://example.invalid");
        channel["key"] = key.into();
        let saved = channels.save_channel(channel).unwrap();
        assert_ne!(saved["channel"]["keyTail"], key);
    }
    channels.shutdown().await;
}
