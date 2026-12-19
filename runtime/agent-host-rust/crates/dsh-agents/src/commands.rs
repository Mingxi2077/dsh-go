use crate::{AgentOp, ChannelError, bad, s};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::path::PathBuf;
pub const MAX: usize = 4 * 1024 * 1024;
fn fits(v: &Value, n: usize) -> bool {
    v.as_str().is_some_and(|v| v.encode_utf16().count() <= n)
}
fn valid(v: &Value, n: usize) -> bool {
    v != "" && fits(v, n)
}
fn number(v: &Value, min: u64) -> bool {
    v.as_u64()
        .is_some_and(|n| (min..=9_007_199_254_740_991).contains(&n))
}
pub fn folder(m: &Value) -> Result<PathBuf, ChannelError> {
    let cwd = if fits(&m["cwd"], 4096) {
        s(m, "cwd")
    } else {
        ""
    };
    if cwd.is_empty() || cwd == "~" || cwd.starts_with("~/") {
        let home =
            std::env::home_dir().ok_or_else(|| crate::failed("home directory unavailable"))?;
        Ok(home.join(cwd.strip_prefix("~/").unwrap_or("")))
    } else {
        Ok(cwd.into())
    }
}
pub(crate) fn room_files(m: &Value) -> Result<Vec<Value>, ChannelError> {
    let Some(files) = m.get("files") else {
        return Ok(vec![]);
    };
    files
        .as_array()
        .ok_or_else(|| bad("files must be an array"))?
        .iter()
        .map(|f| {
            if !f.is_object()
                || !valid(&f["name"], 1024)
                || !valid(&f["mediaType"], 127)
                || !fits(&f["data"], MAX)
                || f.get("size").is_some_and(|v| !number(v, 0))
            {
                return Err(bad("each file needs a name, mediaType and base64 data"));
            }
            let size = STANDARD.decode(s(f, "data")).map_err(bad)?.len();
            Ok(json!({"name":f["name"],"mediaType":f["mediaType"],"data":f["data"],"size":size}))
        })
        .collect()
}
pub fn validate(m: &Value) -> Result<AgentOp, ChannelError> {
    use AgentOp::*;
    let op = m
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("undefined")
        .parse()?;
    let has = |k: &str| m.get(k).is_some();
    let req = |k: &str, n| {
        if valid(&m[k], n) {
            Ok(())
        } else {
            Err(bad(format!("{k} is required")))
        }
    };
    let text = |k: &str, n| valid(&m[k], n) && !s(m, k).trim().is_empty();
    let action = s(m, "action");
    match op {
        Link => req("node", 64)?,
        PeerDefaults if !m["defaults"].as_object().is_some_and(|o| o.len() <= 64) => {
            return Err(bad("defaults is required"));
        }
        RoomOpen => {
            if !text("text", 100000)
                || !m["agents"]
                    .as_array()
                    .is_some_and(|a| a.len() <= 16 && a.iter().all(|v| valid(v, 128)))
            {
                return Err(bad("text and agents are required"));
            }
            if has("modes") && !m["modes"].is_object() {
                return Err(bad("modes must be an object"));
            }
        }
        RoomSay | RoomAnswer if !text("text", 100000) => return Err(bad("text is required")),
        RoomAdd | Rename if !text("title", if op == RoomAdd { 1000 } else { 1024 }) => {
            return Err(bad("title is required"));
        }
        RoomMade
            if !valid(&m["room"], 64) || !valid(&m["task"], 64) || !valid(&m["path"], 4096) =>
        {
            return Err(bad("room, task and path are required"));
        }
        RoomFile if !valid(&m["room"], 64) || !valid(&m["file"], 64) => {
            return Err(bad("room and file are required"));
        }
        RoomDelete => req("room", 64)?,
        RoomSeatRename => {
            if !valid(&m["room"], 64) || !valid(&m["seat"], 128) || !m["name"].is_string() {
                return Err(bad("room, seat and name are required"));
            }
            if !fits(&m["name"], 1024) {
                return Err(bad("name is too long"));
            }
        }
        RoomSeatRemove | RoomSeatRebind if !valid(&m["room"], 64) || !valid(&m["seat"], 128) => {
            return Err(bad("room and seat are required"));
        }
        BackendPathSet => {
            req("backend", 128)?;
            if !m["path"].is_null() && !m["path"].is_string() {
                return Err(bad("path must be a string or null"));
            }
        }
        RoomSeatMode if !valid(&m["room"], 64) || !valid(&m["seat"], 128) || !text("mode", 128) => {
            return Err(bad("room, seat and mode are required"));
        }
        AskAnswer if !valid(&m["key"], 1024) || !valid(&m["ask"], 1024) => {
            return Err(bad("key and ask are required"));
        }
        ApiKeyUse if !has("keyId") || !m["keyId"].is_null() && !fits(&m["keyId"], 128) => {
            return Err(bad("keyId must be a key id or null"));
        }
        Settings => {
            if has("scanWsl") && !m["scanWsl"].is_boolean() {
                return Err(bad("scanWsl must be a boolean"));
            }
            if has("idleMinutes")
                && !matches!(m["idleMinutes"].as_u64(), Some(0 | 5 | 10 | 30 | 60))
            {
                return Err(bad("idleMinutes must be 0, 5, 10, 30 or 60"));
            }
            if has("maxLive") && !matches!(m["maxLive"].as_u64(), Some(1..=8)) {
                return Err(bad("maxLive must be an integer from 1 to 8"));
            }
        }
        Preview => {
            req("sessionId", 512)?;
            if has("limit") && !number(&m["limit"], 1) {
                return Err(bad("limit must be a positive integer"));
            }
        }
        Auth if has("backend") => {
            if !matches!(action, "status" | "login" | "cancel" | "submit" | "logout") {
                return Err(bad(
                    "action must be status, login, cancel, submit or logout",
                ));
            }
            if has("type") && !matches!(s(m, "type"), "oauth" | "api_key") {
                return Err(bad("type must be oauth or api_key"));
            }
        }
        Auth if !matches!(action, "status" | "login") => {
            return Err(bad("action must be status or login"));
        }
        Open => {
            req("backend", 128)?;
            match s(&m["target"], "kind") {
                "create" => {}
                "resume" => {
                    if !valid(&m["target"]["sessionId"], 512) {
                        return Err(bad("target.sessionId is required"));
                    }
                }
                _ => return Err(bad("target.kind must be create or resume")),
            }
        }
        CloseAll if has("backend") && !valid(&m["backend"], 128) => {
            return Err(bad("backend must be a nonempty backend id"));
        }
        Submit
            if !fits(&m["input"]["text"], 1 << 20)
                || !valid(&m["input"]["clientMessageId"], 256) =>
        {
            return Err(bad("input.text and input.clientMessageId are required"));
        }
        Submission => req("clientMessageId", 256)?,
        Cancel
            if !m["target"].is_null()
                && (!valid(&m["target"]["instanceId"], 128)
                    || !number(&m["target"]["turnToken"], 1)) =>
        {
            return Err(bad(
                "target needs instanceId and a positive integer turnToken",
            ));
        }
        Permission
            if !matches!(
                s(&m["decision"], "kind"),
                "allow-once" | "allow-always" | "reject"
            ) =>
        {
            return Err(bad(
                "decision.kind must be allow-once, allow-always or reject",
            ));
        }
        Question
            if !has("answers")
                || !m["answers"].is_null() && !m["answers"]["answers"].is_array() =>
        {
            return Err(bad("answers must be { answers: [...] } or null"));
        }
        Mode | Model => req(op.as_str(), 256)?,
        Effort if !has("effort") || !m["effort"].is_null() && !valid(&m["effort"], 256) => {
            return Err(bad("effort must be a level id or null"));
        }
        Context if has("detail") && !matches!(s(m, "detail"), "summary" | "full") => {
            return Err(bad("detail must be summary or full"));
        }
        Goal => match action {
            "pause" | "resume" | "clear" => {}
            "set" => {
                if !text("objective", 65536) {
                    return Err(bad("objective is required"));
                }
                if has("tokenBudget") && !number(&m["tokenBudget"], 1) {
                    return Err(bad("tokenBudget must be a positive integer"));
                }
            }
            _ => return Err(bad("action must be set, pause, resume or clear")),
        },
        SubagentStop | SubagentHistory => {
            req("agentId", 512)?;
            if op == SubagentHistory
                && let Some(w) = m.get("window")
            {
                if !number(&w["count"], 1) || !number(&w["skipFromStart"], 0) {
                    return Err(bad(
                        "window needs a positive integer count and a non-negative integer skipFromStart",
                    ));
                }
                if w.get("sourceCursor").is_some() && !valid(&w["sourceCursor"], 4096) {
                    return Err(bad("window.sourceCursor must be a string"));
                }
            }
        }
        TaskStop | TaskOutput => req("taskId", 512)?,
        McpToggle | McpReconnect => {
            if op == McpToggle && !m["enabled"].is_boolean() {
                return Err(bad("enabled must be true or false"));
            }
            req("server", 512)?
        }
        InstructionFile => req("path", 4096)?,
        InstructionFileSave if !valid(&m["path"], 4096) || !fits(&m["text"], MAX) => {
            return Err(bad("path and text are required"));
        }
        PutFile if !valid(&m["name"], 1024) || !fits(&m["data"], MAX) => {
            return Err(bad("name and data are required"));
        }
        _ => {}
    }
    Ok(op)
}
