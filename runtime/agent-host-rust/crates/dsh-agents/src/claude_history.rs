use crate::{Reply, s};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

pub(crate) fn query(cwd: Option<&str>, id: Option<&str>, limit: usize) -> Reply {
    let Some(root) = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".claude")))
    else {
        return Ok(if id.is_some() { Value::Null } else { json!([]) });
    };
    let projects = match fs::read_dir(root.join("projects")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(if id.is_some() { Value::Null } else { json!([]) });
        }
        Err(error) => return Err(error.into()),
    };
    let mut sessions = Vec::new();
    for project in projects {
        let project = project?;
        if !project.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(project.path())? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|v| v.to_str()) != Some("jsonl")
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let Some(session_id) = path.file_stem().and_then(|v| v.to_str()) else {
                continue;
            };
            if id.is_some_and(|id| id != session_id) {
                continue;
            }
            let (info, events) = match read(&path, session_id, id.is_some()) {
                Ok(session) => session,
                Err(_) if id.is_none() => continue,
                Err(error) => return Err(error.into()),
            };
            if info["cwd"].is_null() || cwd.is_some_and(|cwd| !same_folder(cwd, s(&info, "cwd"))) {
                continue;
            }
            if id.is_some() {
                let offset = events.len().saturating_sub(limit);
                return Ok(json!({"events":&events[offset..],"hasEarlier":offset > 0}));
            }
            sessions.push(info);
        }
    }
    Ok(if id.is_some() {
        Value::Null
    } else {
        json!(sessions)
    })
}

fn same_folder(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.replace('\\', "/")
            .trim_end_matches('/')
            .eq_ignore_ascii_case(b.replace('\\', "/").trim_end_matches('/'))
    } else {
        Path::new(a) == Path::new(b)
    }
}

fn read(path: &Path, id: &str, preview: bool) -> io::Result<(Value, Vec<Value>)> {
    let mut file = BufReader::new(fs::File::open(path)?);
    let mut row = json!({"id":id,"title":""});
    let mut created = None;
    let mut updated = None;
    let mut events = Vec::new();
    let mut turn = 0;
    let mut line = String::new();
    while file.read_line(&mut line)? != 0 {
        if line.trim().is_empty() {
            line.clear();
            continue;
        }
        let entry = serde_json::from_str::<Value>(&line);
        let complete = line.ends_with('\n');
        line.clear();
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if !complete && error.is_eof() => break,
            Err(error) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", path.display()),
                ));
            }
        };
        if entry["isSidechain"] == true {
            continue;
        }
        if row["cwd"].is_null() && entry["cwd"].is_string() {
            row["cwd"] = entry["cwd"].clone();
        }
        if let Some(title) = entry["customTitle"]
            .as_str()
            .or_else(|| entry["summary"].as_str())
        {
            row["title"] = title.into();
        }
        let source = s(&entry, "type");
        if !matches!(source, "user" | "assistant") || entry["isMeta"] == true {
            continue;
        }
        let time = time::OffsetDateTime::parse(
            s(&entry, "timestamp"),
            &time::format_description::well_known::Rfc3339,
        )
        .ok()
        .and_then(|stamp| u64::try_from(stamp.unix_timestamp_nanos() / 1_000_000).ok());
        if let Some(time) = time {
            created = Some(created.map_or(time, |old: u64| old.min(time)));
            updated = Some(updated.map_or(time, |old: u64| old.max(time)));
        }
        let message = &entry["message"];
        if message["model"].is_string() {
            row["model"] = message["model"].clone();
        }
        let content = match message["content"].as_str() {
            Some(text) => vec![json!({"type":"text","text":text})],
            None => message["content"].as_array().cloned().unwrap_or_default(),
        };
        let text = content
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if source == "user" && !text.trim().is_empty() && row["title"] == "" {
            row["title"] = text.lines().next().unwrap_or_default().into();
        }
        if !preview {
            continue;
        }
        let anchor = &entry["uuid"];
        let time = time.unwrap_or_default();
        if !text.is_empty() {
            let seq = events.len() + 1;
            if source == "user" {
                turn += 1;
                events.push(json!({"type":"user.message","source":"user","seq":seq,"turn":turn,"time":time,"id":anchor,"anchor":anchor,"text":text,"blocks":[{"type":"text","text":text}]}));
            } else {
                events.push(json!({"type":"assistant.message","seq":seq,"turn":turn,"time":time,"anchor":anchor,"attemptId":anchor,"step":1,"canonical":true,"blocks":[{"type":"text","text":text}]}));
            }
        }
        for block in content {
            let seq = events.len() + 1;
            match s(&block, "type") {
                "tool_use" => events.push(json!({"type":"tool.call","seq":seq,"turn":turn,"time":time,"callId":block["id"],"name":block["name"],"argsJson":block["input"].to_string()})),
                "tool_result" => events.push(json!({"type":"tool.result","seq":seq,"turn":turn,"time":time,"callId":block["tool_use_id"],"text":block["content"].as_str().map(str::to_owned).unwrap_or_else(|| block["content"].to_string())})),
                _ => (),
            }
        }
    }
    if let Some(time) = created {
        row["createdAt"] = time.into();
    }
    if let Some(time) = updated {
        row["updatedAt"] = time.into();
    }
    Ok((row, events))
}
