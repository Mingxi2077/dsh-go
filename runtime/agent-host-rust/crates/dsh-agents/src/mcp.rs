//! Standalone forwarding process: no Tokio runtime, store, or desktop startup.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
fn write(message: Value) -> io::Result<()> {
    let mut message = message;
    message["jsonrpc"] = "2.0".into();
    writeln!(io::stdout().lock(), "{message}")
}
type Pending = Arc<Mutex<HashMap<Value, TcpStream>>>;
fn request(mut stream: TcpStream, url: &str, token: &str, params: &Value) -> io::Result<Value> {
    let body = json!({"tool":params["name"],"args":params["arguments"]}).to_string();
    write!(
        stream,
        "POST / HTTP/1.1\r\nHost: {url}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut bytes = String::new();
    stream.read_to_string(&mut bytes)?;
    let (headers, text) = bytes
        .split_once("\r\n\r\n")
        .ok_or_else(|| io::Error::other("missing HTTP headers"))?;
    let reply: Value = serde_json::from_str(text)?;
    let mut out =
        json!({"content":[{"type":"text","text":reply.get("text").unwrap_or(&reply["error"])}]});
    if !headers.starts_with("HTTP/1.1 2") {
        out["isError"] = true.into()
    }
    Ok(out)
}
pub fn run_peers_mcp_stdio(config_path: impl AsRef<Path>) -> io::Result<()> {
    let config: Value = serde_json::from_slice(&std::fs::read(config_path)?)?;
    let addr: SocketAddr = config["url"]
        .as_str()
        .and_then(|s| s.strip_prefix("http://"))
        .and_then(|s| s.trim_end_matches('/').parse().ok())
        .filter(|a: &SocketAddr| a.ip().is_loopback())
        .ok_or_else(|| io::Error::other("invalid peer address"))?;
    let token = config["token"]
        .as_str()
        .ok_or_else(|| io::Error::other("missing token"))?;
    let spec: Value = serde_json::from_str(include_str!("peer-tools.json"))?;
    let calls: Pending = Default::default();
    for line in io::stdin().lock().lines() {
        let Ok(msg) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        let id = msg["id"].clone();
        let p = &msg["params"];
        let method = msg["method"].as_str().unwrap_or("");
        let result = match method {
            "initialize" => {
                json!({"protocolVersion":p["protocolVersion"],"capabilities":{"tools":{}},"instructions":spec["about"],"serverInfo":{"name":"peers","title":"Other agents","version":"1.0.0","description":spec["about"]}})
            }
            "tools/list" => json!({"tools":spec["tools"]}),
            "ping" => json!({}),
            "notifications/cancelled" => {
                if let Some(s) = calls
                    .lock()
                    .expect("calls lock poisoned")
                    .remove(&p["requestId"])
                {
                    let _ = s.shutdown(Shutdown::Both);
                }
                continue;
            }
            "tools/call" => {
                if !spec["tools"]
                    .as_array()
                    .expect("MCP tool list")
                    .iter()
                    .any(|t| t["name"] == p["name"])
                {
                    write(
                        json!({"id":id,"error":{"code":-32602,"message":format!("unknown tool {}",p["name"].as_str().unwrap_or(""))}}),
                    )?;
                    continue;
                }
                let stream = match TcpStream::connect(addr) {
                    Ok(s) => s,
                    Err(e) => {
                        write(json!({"id":id,"result":failure(e)}))?;
                        continue;
                    }
                };
                calls
                    .lock()
                    .expect("calls lock poisoned")
                    .insert(id.clone(), stream.try_clone()?);
                let calls = calls.clone();
                let token = token.to_owned();
                let params = p.clone();
                thread::spawn(move || {
                    let (tx, rx) = mpsc::channel::<()>();
                    if let Some(progress) = params["_meta"].get("progressToken").cloned() {
                        thread::spawn(move || {
                            let mut n = 0;
                            while matches!(
                                rx.recv_timeout(Duration::from_secs(30)),
                                Err(mpsc::RecvTimeoutError::Timeout)
                            ) {
                                n += 1;
                                if write(json!({"method":"notifications/progress","params":{"progressToken":progress,"progress":n}})).is_err(){break}
                            }
                        });
                    }
                    let res =
                        request(stream, &addr.to_string(), &token, &params).unwrap_or_else(failure);
                    drop(tx);
                    if calls
                        .lock()
                        .expect("calls lock poisoned")
                        .remove(&id)
                        .is_some()
                    {
                        let _ = write(json!({"id":id,"result":res}));
                    }
                });
                continue;
            }
            _ => {
                if msg.get("id").is_some() {
                    write(
                        json!({"id":id,"error":{"code":-32601,"message":format!("method not found: {method}")}}),
                    )?
                }
                continue;
            }
        };
        write(json!({"id":id,"result":result}))?;
    }
    for (_, stream) in calls.lock().expect("calls lock poisoned").drain() {
        let _ = stream.shutdown(Shutdown::Both);
    }
    Ok(())
}
fn failure(e: io::Error) -> Value {
    json!({"isError":true,"content":[{"type":"text","text":format!("The host does not answer: {e}")}]})
}
