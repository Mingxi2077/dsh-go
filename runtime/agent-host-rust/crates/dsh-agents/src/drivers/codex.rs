use super::*;
use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::{Mutex, oneshot};
pub(crate) fn mode_id(id: &str) -> Result<&str, crate::ChannelError> {
    match id {
        "default" | "auto" => Ok("auto"),
        "bypassPermissions" | "full-access" => Ok("full-access"),
        "read-only" => Ok("read-only"),
        _ => Err(crate::err("unsupported", format!("Codex mode {id}"))),
    }
}
fn mode_fields(
    id: &str,
    cwd: &std::path::Path,
) -> Result<(&'static str, &'static str, Value), crate::ChannelError> {
    Ok(match mode_id(id)? {
        "read-only" => (
            "on-request",
            "read-only",
            json!({"type":"readOnly","networkAccess":false}),
        ),
        "full-access" => (
            "never",
            "danger-full-access",
            json!({"type":"dangerFullAccess"}),
        ),
        _ => (
            "on-request",
            "workspace-write",
            json!({"type":"workspaceWrite","writableRoots":[cwd],"networkAccess":false,"excludeTmpdirEnvVar":false,"excludeSlashTmp":false}),
        ),
    })
}
#[derive(Default)]
pub struct Pool(Mutex<HashMap<[u8; 32], Weak<Transport>>>);
struct Transport {
    next: AtomicU64,
    tx: mpsc::UnboundedSender<Packet>,
}
enum Packet {
    Call(Value, oneshot::Sender<Reply>),
    Send(Value),
    Listen(String, Option<Events>),
}
impl Transport {
    async fn call(&self, method: &str, params: Value) -> Reply {
        let (tx, rx) = oneshot::channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.tx
            .send(Packet::Call(
                json!({"method":method,"params":params,"id":id}),
                tx,
            ))
            .map_err(failed)?;
        if matches!(method, "initialize" | "thread/start" | "thread/resume") {
            return tokio::time::timeout(Duration::from_secs(25), rx)
                .await
                .map_err(|_| crate::err("timeout", format!("Codex {method} timed out")))?
                .map_err(failed)?;
        }
        rx.await.map_err(failed)?
    }
    fn send(&self, v: Value) -> Result<(), crate::ChannelError> {
        self.tx.send(Packet::Send(v)).map_err(failed)
    }
}
async fn pump(
    mut process: Process,
    mut rx: mpsc::UnboundedReceiver<Packet>,
) -> Result<(), crate::ChannelError> {
    let mut calls = HashMap::new();
    let mut sessions = HashMap::<String, Events>::new();
    loop {
        tokio::select! {
            packet = rx.recv() => {
                match packet {
                    None => {
                        terminate(&mut process.child).await?;
                        return Ok(());
                    }
                    Some(Packet::Call(m, tx)) => {
                        calls.insert(m["id"].clone(), tx);
                        process.send(m).await?
                    }
                    Some(Packet::Send(m)) => process.send(m).await?,
                    Some(Packet::Listen(id, Some(tx))) => {
                        sessions.insert(id, tx);
                    }
                    Some(Packet::Listen(id, None)) => {
                        sessions.remove(&id);
                    }
                }
            },
            row = process.read() => {
                let m = row?;
                if m["method"].is_null() {
                    if let Some(tx) = calls.remove(&m["id"]) {
                        let _ = tx.send(result(m));
                    }
                } else if let Some(tx) = sessions.get(s(&m["params"], "threadId")) {
                    emit(tx, m)
                }
            },
        }
    }
}
pub struct Lease {
    rpc: Arc<Transport>,
    thread: String,
    cwd: PathBuf,
    rx: mpsc::UnboundedReceiver<Value>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.rpc.tx.send(Packet::Listen(self.thread.clone(), None));
    }
}
impl Pool {
    async fn transport(&self, spec: &Spec) -> Result<Arc<Transport>, crate::ChannelError> {
        let mut pool = self.0.lock().await;
        use sha2::{Digest, Sha256};
        // A changed account, command, or endpoint must never inherit another app-server's credentials.
        let profile: [u8; 32] = Sha256::digest(
            serde_json::to_vec(&(&spec.program, &spec.args, &spec.environment)).map_err(failed)?,
        )
        .into();
        pool.retain(|_, w| w.strong_count() > 0);
        let rpc = if let Some(rpc) = pool.get(&profile).and_then(Weak::upgrade) {
            rpc
        } else {
            let p = Process::spawn(spec)?;
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                if let Err(e) = pump(p, rx).await {
                    eprintln!("codex: {e}")
                }
            });
            let rpc = Arc::new(Transport {
                next: AtomicU64::new(1),
                tx,
            });
            rpc.call(
                "initialize",
                json!({"clientInfo":{"name":"dsh-go","version":"1"},"capabilities":{"experimentalApi":true}}),
            )
            .await?;
            rpc.send(json!({"method":"initialized"}))?;
            pool.insert(profile, Arc::downgrade(&rpc));
            rpc
        };
        Ok(rpc)
    }
    pub async fn lease(&self, spec: Spec) -> Result<Lease, crate::ChannelError> {
        let rpc = self.transport(&spec).await?;
        let mut params = json!({"cwd":spec.cwd});
        if let Some(mode) = spec.mode.as_deref() {
            let (approval, sandbox, _) = mode_fields(mode, &spec.cwd)?;
            params["approvalPolicy"] = approval.into();
            params["sandbox"] = sandbox.into();
        }
        if let Some(mcp) = spec.mcp {
            params["config"] =
                json!({"mcp_servers.peers":{"command":mcp["command"],"args":mcp["args"]}});
        }
        let method = if let Some(id) = spec.resume {
            params["threadId"] = id.into();
            "thread/resume"
        } else {
            "thread/start"
        };
        let reply = rpc.call(method, params).await?;
        let thread = reply["thread"]["id"]
            .as_str()
            .ok_or_else(|| failed("missing thread id"))?
            .to_owned();
        let (tx, rx) = mpsc::unbounded_channel();
        rpc.tx
            .send(Packet::Listen(thread.clone(), Some(tx)))
            .map_err(failed)?;
        Ok(Lease {
            rpc,
            thread,
            cwd: spec.cwd,
            rx,
        })
    }
}
impl Pool {
    pub async fn sessions(&self, spec: &Spec, cwd: Option<&str>) -> Reply {
        let rpc = self.transport(spec).await?;
        let mut rows = std::collections::BTreeMap::new();
        let mut cursor: Option<String> = None;
        let mut remaining = 500;
        while remaining > 0 {
            let mut params = json!({"archived":false,"sortKey":"recency_at","sortDirection":"desc","modelProviders":[],"limit":remaining.min(200)});
            if let Some(cwd) = cwd {
                params["cwd"] = cwd.into();
            }
            if let Some(cursor) = cursor.as_deref() {
                params["cursor"] = cursor.into();
            }
            let answer = rpc.call("thread/list", params).await?;
            let data = answer["data"]
                .as_array()
                .ok_or_else(|| failed("invalid thread/list data"))?;
            for raw in data.iter().take(remaining) {
                let Some(id) = raw["id"].as_str().filter(|s| !s.is_empty()) else {
                    continue;
                };
                if raw["ephemeral"] == true
                    || raw["parentThreadId"].is_string()
                    || raw["source"]["subAgent"].is_object()
                {
                    continue;
                }
                let cwd = s(raw, "cwd");
                let title = [
                    s(raw, "name").trim(),
                    s(raw, "preview").trim(),
                    std::path::Path::new(cwd)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default(),
                    id,
                ]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or(id);
                let created = raw["createdAt"].as_i64().unwrap_or(0);
                let updated = raw["updatedAt"]
                    .as_i64()
                    .unwrap_or(created)
                    .max(raw["recencyAt"].as_i64().unwrap_or(0));
                let mut row = json!({"id":id,"title":title,"cwd":cwd,"createdAt":created.saturating_mul(1000),"updatedAt":updated.saturating_mul(1000)});
                if let Some(model) = raw["model"].as_str().filter(|s| !s.is_empty()) {
                    row["model"] = model.into();
                }
                rows.insert(id.to_owned(), row);
            }
            remaining = remaining.saturating_sub(data.len());
            let next = answer["nextCursor"].as_str().filter(|s| !s.is_empty());
            if next.is_none() || next == cursor.as_deref() || data.is_empty() {
                break;
            }
            // The response owns the cursor, so carry it in the next request.
            cursor = next.map(str::to_owned);
        }
        let mut rows = rows.into_values().collect::<Vec<_>>();
        rows.sort_by_key(|row| std::cmp::Reverse(row["updatedAt"].as_i64().unwrap_or_default()));
        Ok(json!(rows))
    }
    pub async fn preview(&self, spec: &Spec, id: &str, limit: usize) -> Reply {
        let rpc = self.transport(spec).await?;
        let reply = match rpc
            .call("thread/read", json!({"threadId":id,"includeTurns":true}))
            .await
        {
            Ok(reply) => reply,
            Err(e)
                if e.message.contains("not found")
                    || e.message.contains("does not exist")
                    || e.message.contains("no rollout") =>
            {
                return Ok(Value::Null);
            }
            Err(e) => return Err(e),
        };
        let thread = &reply["thread"];
        let turns = thread["turns"]
            .as_array()
            .ok_or_else(|| failed("invalid thread/read turns"))?;
        let mut events = Vec::new();
        let mut starts = Vec::new();
        for (turn, row) in turns.iter().enumerate() {
            let start = events.len();
            let time = row["startedAt"]
                .as_i64()
                .or_else(|| thread["createdAt"].as_i64())
                .unwrap_or_default()
                .saturating_mul(1000);
            for item in row["items"].as_array().into_iter().flatten() {
                let Some(id) = item["id"].as_str() else {
                    continue;
                };
                let seq = events.len() + 1;
                let turn = turn + 1;
                let event = match s(item, "type") {
                    "userMessage" => {
                        let text = item["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        json!({"type":"user.message","seq":seq,"turn":turn,"anchor":id,"id":id,"time":time,"source":"user","text":text,"blocks":[{"type":"text","text":text}]})
                    }
                    "agentMessage" => {
                        json!({"type":"assistant.message","seq":seq,"turn":turn,"anchor":id,"attemptId":id,"step":1,"time":time,"canonical":true,"blocks":[{"type":"text","text":s(item,"text")}]})
                    }
                    "commandExecution"
                    | "fileChange"
                    | "mcpToolCall"
                    | "dynamicToolCall"
                    | "webSearch"
                    | "imageView"
                    | "imageGeneration"
                    | "collabAgentToolCall" => {
                        events.push(json!({"type":"tool.call","seq":seq,"turn":turn,"time":time,"callId":id,"name":item["type"],"argsJson":item.to_string()}));
                        let output = [
                            &item["aggregatedOutput"],
                            &item["result"],
                            &item["error"],
                            &item["contentItems"],
                        ]
                        .into_iter()
                        .find(|v| !v.is_null());
                        let text = output
                            .map(|v| {
                                v.as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| v.to_string())
                            })
                            .unwrap_or_default();
                        json!({"type":"tool.result","seq":seq+1,"turn":turn,"time":time,"callId":id,"status":item["status"],"text":text})
                    }
                    _ => continue,
                };
                events.push(event);
            }
            if let Some(user) = events[start..]
                .iter()
                .position(|event| event["type"] == "user.message")
            {
                starts.push(start + user);
            }
        }
        let cutoff = events.len().saturating_sub(limit);
        let offset = starts
            .iter()
            .copied()
            .find(|&start| start >= cutoff)
            .or_else(|| starts.last().copied())
            .unwrap_or_default();
        Ok(json!({"events":&events[offset..],"hasEarlier":offset > 0}))
    }
}
#[async_trait]
impl AgentDriver for Lease {
    fn codex_controls(&self) -> Option<Controls> {
        Some(Controls {
            thread: self.thread.clone(),
            cwd: self.cwd.clone(),
            rpc: self.rpc.clone(),
        })
    }
    fn id(&self) -> &str {
        &self.thread
    }
    async fn turn(&mut self, input: Value, ctl: &mut Input, out: &Events) -> Reply {
        let mut items = vec![json!({"type":"text","text":input["text"]})];
        for image in input["images"].as_array().into_iter().flatten() {
            items.push(json!({"type":"image","url":format!("data:{};base64,{}",s(image,"mediaType"),s(image,"base64"))}))
        }
        let mut params = json!({"threadId":self.thread,"input":items,"effort":input["effort"],"model":input["model"]});
        if let Some(mode) = input["mode"].as_str() {
            let (approval, _, policy) = mode_fields(mode, &self.cwd)?;
            params["approvalPolicy"] = approval.into();
            params["sandboxPolicy"] = policy;
        }
        let started = self.rpc.call("turn/start", params).await?;
        emit(out, json!({"type":"driver.accepted"}));
        let turn = &started["turn"]["id"];
        let mut approvals = HashMap::new();
        loop {
            tokio::select! {
                cmd = ctl.recv() => {
                    match cmd {
                        Some(Control::Answer(id, d)) => {
                            if let Some(req) = approvals.remove(&id) {
                                self.rpc.send(json!({"id":req,"result":{"decision":match s(&d,"kind"){"reject"=>"decline","allow-always"=>"acceptForSession",_=>"accept"}}}))?
                            }
                        }
                        _ => {
                            self.rpc
                                .call(
                                    "turn/interrupt",
                                    json!({"threadId":self.thread,"turnId":turn}),
                                )
                                .await?;
                            return Ok("cancelled".into());
                        }
                    }
                },
                m = self.rx.recv() => {
                    let m = m.ok_or_else(|| failed("codex disconnected"))?;
                    let p = &m["params"];
                    if !p["turnId"].is_null() && &p["turnId"] != turn {
                        continue;
                    }
                    match s(&m, "method") {
                        "item/agentMessage/delta" => delta(out, "text", s(p, "delta")),
                        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
                            delta(out, "reasoning", s(p, "delta"))
                        }
                        "item/commandExecution/outputDelta" => emit(
                            out,
                            json!({"type":"tool.output","callId":p["itemId"],"text":p["delta"]}),
                        ),
                        "item/started" | "item/completed"
                            if matches!(
                                s(&p["item"], "type"),
                                "commandExecution" | "fileChange" | "mcpToolCall"
                            ) =>
                        {
                            emit(
                                out,
                                json!({"type":if m["method"]=="item/started"{"tool.call"}else{"tool.result"},"callId":p["item"]["id"],"name":p["item"]["type"],"argsJson":p["item"].to_string()}),
                            )
                        }
                        "turn/completed" if &p["turn"]["id"] == turn => {
                            return Ok(p["turn"]["status"].clone());
                        }
                        method if method.ends_with("/requestApproval") => {
                            approvals.insert(id_string(&m["id"]), m["id"].clone());
                            permission(out, &m["id"], p)
                        }
                        _ => {}
                    }
                },
            }
        }
    }
}

#[derive(Clone)]
pub struct Controls {
    thread: String,
    cwd: PathBuf,
    rpc: Arc<Transport>,
}
impl Controls {
    pub async fn command(&self, op: crate::AgentOp, m: &Value) -> Reply {
        use crate::AgentOp::*;
        let mut params = json!({"threadId":self.thread});
        let method = match op {
            Account => {
                let reply = self
                    .rpc
                    .call("account/read", json!({"refreshToken":false}))
                    .await?;
                let account = &reply["account"];
                let mut info = json!({"provider":account["provider"].as_str().unwrap_or("openai")});
                if let Some(plan) = account["planType"].as_str() {
                    info["subscription"] = plan.into()
                }
                return Ok(info);
            }
            Mode => {
                let mode = mode_id(s(m, "mode"))?;
                let (approval, _, policy) = mode_fields(mode, &self.cwd)?;
                params["approvalPolicy"] = approval.into();
                params["sandboxPolicy"] = policy;
                self.rpc.call("thread/settings/update", params).await?;
                return Ok(json!({"mode": mode}));
            }
            Model | Effort => {
                params[op.as_str()] = m[op.as_str()].clone();
                "thread/settings/update"
            }
            Compact => "thread/compact/start",
            Rename => {
                params["name"] = m["title"].clone();
                "thread/name/set"
            }
            Goal => {
                params["origin"] = "user".into();
                if m["action"] == "clear" {
                    "thread/goal/clear"
                } else {
                    params["status"] = if m["action"] == "pause" {
                        "paused"
                    } else {
                        "active"
                    }
                    .into();
                    if m["action"] == "set" {
                        params["objective"] = m["objective"].clone();
                        if let Some(n) = m.get("tokenBudget") {
                            params["tokenBudget"] = n.clone()
                        }
                    }
                    "thread/goal/set"
                }
            }
            McpReconnect => {
                params = json!({});
                "config/mcpServer/reload"
            }
            _ => return Err(crate::err("unsupported", op.as_str())),
        };
        self.rpc.call(method, params).await?;
        Ok(json!({}))
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn codex_startup_rpc_deadlines() {
    let (tx, _pending) = mpsc::unbounded_channel();
    let rpc = Transport {
        next: AtomicU64::new(1),
        tx,
    };
    for method in ["initialize", "thread/start", "thread/resume"] {
        let result =
            tokio::time::timeout(Duration::from_secs(30), rpc.call(method, Value::Null)).await;
        assert_eq!(
            result.expect("missing RPC deadline").unwrap_err().code,
            "timeout"
        );
    }
}
