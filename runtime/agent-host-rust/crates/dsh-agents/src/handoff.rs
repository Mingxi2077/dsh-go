use crate::{s, session::SessionActor};
use serde_json::{Value, json};
use std::collections::HashMap;
fn source(event: &Value, i: usize) -> Value {
    let mut src = json!({"eventIndex":i,"type":event["type"]});
    if let Some(n) = event.get("seq") {
        src["seq"] = n.clone()
    }
    src
}
fn push(packet: &mut Value, k: &str, v: Value) {
    packet[k].as_array_mut().expect("packet list").push(v)
}
pub fn packet(a: &SessionActor) -> Value {
    let mut packet = json!({"v":1,"scope":"retained-session-log","source":{"key":a.key,"backendId":a.backend,"sessionId":a.session_id,"eventCount":a.log.len()},
 "goals":[],"completed":[],"decisions":[],"constraints":[],"files":[],"changes":[],"todo":[],"verifications":[],"userLimits":[],"userMessages":[]});
    let mut calls = HashMap::new();
    let mut todo = None;
    for (i, e) in a.log.iter().enumerate() {
        let src = source(e, i);
        let call = || json!([e["parentCallId"], e["turn"], e["step"], e["callId"]]);
        match s(e, "type") {
            "session.reset" => {
                calls.clear();
                todo = None;
                packet["goals"] = json!([])
            }
            "goal.change" if e["operation"] == "clear" => packet["goals"] = json!([]),
            "goal.change" if e["operation"] != "round" && e["goal"].is_object() => {
                let mut goal = json!({"source":src});
                for k in ["id", "objective", "phase", "blockedReason"] {
                    if let Some(v) = e["goal"].get(k) {
                        goal[k] = v.clone()
                    }
                }
                packet["goals"] = json!([goal])
            }
            "todo.write" => todo = Some((e, src)),
            "user.message" if e["source"] == "user" => push(
                &mut packet,
                "userMessages",
                json!({"text":e["text"],"source":src}),
            ),
            "tool.call" => {
                calls.insert(call(), (e, src));
            }
            "tool.result" => {
                let p = &e["presentation"];
                let origin = calls.remove(&call());
                let card = s(p, "card");
                if card == "terminal" {
                    let view = origin
                        .as_ref()
                        .map(|(e, _)| &e["presentation"])
                        .unwrap_or(&Value::Null);
                    push(
                        &mut packet,
                        "verifications",
                        json!({"kind":"terminal-result","title":p.get("title").unwrap_or(&view["title"]),"cwd":view["cwd"],"exitCode":p["exitCode"],"signal":p["signal"],"isError":e["isError"],"output":p["output"],"source":src,"callSource":origin.as_ref().map(|(_,s)|s)}),
                    )
                }
                if e["isError"] == true {
                    continue;
                }
                let items = match card {
                    "diff" => &p["diffs"],
                    "read" => {
                        if p.get("path").is_some() {
                            push(
                                &mut packet,
                                "files",
                                json!({"path":p["path"],"kind":"read","source":src}),
                            )
                        }
                        continue;
                    }
                    "search" if p["shape"] == "paths" => &p["paths"],
                    "files" | "search" => &p["files"],
                    _ => continue,
                };
                for (index, item) in items.as_array().into_iter().flatten().enumerate() {
                    let mut src = src.clone();
                    src["itemIndex"] = index.into();
                    let mut file = json!({"path":item.get("path").unwrap_or(item),"source":src});
                    match card {
                        "diff" => {
                            file["kind"] = "changed".into();
                            push(&mut packet, "changes", json!({"source":src,"diff":item}))
                        }
                        "files" => {
                            file["kind"] = "deliverable".into();
                            for key in ["target", "description", "size", "mtimeMs"] {
                                if let Some(v) = item.get(key) {
                                    file[key] = v.clone()
                                }
                            }
                        }
                        _ => {
                            file["kind"] = "search".into();
                            file["resultTruncated"] = p["truncated"].clone()
                        }
                    }
                    push(&mut packet, "files", file);
                    if card == "diff" && item.get("movePath").is_some() {
                        push(
                            &mut packet,
                            "files",
                            json!({"path":item["movePath"],"kind":"move-target","source":src}),
                        )
                    }
                }
            }
            _ => {}
        }
    }
    if let Some((todo, mut src)) = todo {
        for (i, item) in todo["items"].as_array().into_iter().flatten().enumerate() {
            src["itemIndex"] = i.into();
            push(
                &mut packet,
                if item["status"] == "completed" {
                    "completed"
                } else {
                    "todo"
                },
                json!({"kind":"todo-status","text":item["content"],"status":item["status"],"source":src}),
            )
        }
    }
    packet
}
