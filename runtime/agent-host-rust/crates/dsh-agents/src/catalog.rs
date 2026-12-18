use crate::{AgentOp, Reply, bad, drivers::Spec, err, failed, files::save, s, uid};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
const TARGETS: [&str; 4] = ["claude", "codex", "acp:agy", "acp:pi"];
pub(crate) fn resolve_command(command: &str) -> String {
    #[cfg(windows)]
    if let Some(path) = windows_candidates(command).into_iter().next() {
        return path;
    }
    command.to_owned()
}

#[cfg(windows)]
fn windows_candidates(command: &str) -> Vec<String> {
    use std::{env, path::Path};
    let command_path = Path::new(command);
    if command_path.components().count() != 1 || command_path.file_name().is_none() {
        return vec![];
    }
    let search = |(dir, suffix): (PathBuf, &str)| {
        let path = dir.join(format!("{command}{suffix}"));
        (path.is_absolute() && path.is_file()).then_some(path)
    };
    let explicit_extension = command_path.extension().is_some();
    let suffixes: &[&str] = if explicit_extension {
        &[""]
    } else {
        &[".exe", ".cmd", ".bat"]
    };
    let mut candidates = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            candidates.extend(
                suffixes
                    .iter()
                    .filter_map(|suffix| search((dir.clone(), suffix))),
            );
        }
    }
    if !explicit_extension {
        if command.eq_ignore_ascii_case("codex")
            && let Some(latest) = env::var_os("LOCALAPPDATA")
                .and_then(|base| {
                    std::fs::read_dir(PathBuf::from(base).join("OpenAI/Codex/bin")).ok()
                })
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let path = entry.path().join("codex.exe");
                    let meta = path.metadata().ok()?;
                    if !path.is_absolute() || !meta.is_file() {
                        return None;
                    }
                    let modified = meta.modified().ok()?;
                    let name = entry.file_name();
                    let version = name.to_str().and_then(|n| {
                        let mut parts = n.trim_start_matches('v').split('.');
                        let version = (
                            parts.next()?.parse::<u64>().ok()?,
                            parts.next()?.parse::<u64>().ok()?,
                            parts.next()?.parse::<u64>().ok()?,
                        );
                        parts.next().is_none().then_some(version)
                    });
                    Some((version, modified, path))
                })
                .max()
                .map(|(_, _, path)| path)
        {
            candidates.push(latest);
        }
        candidates.extend(
            env::var_os("APPDATA").and_then(|p| search((PathBuf::from(p).join("npm"), ".cmd"))),
        );
        if let Some(home) = env::var_os("USERPROFILE").map(PathBuf::from) {
            candidates.extend(
                [".local/bin", ".cargo/bin"]
                    .into_iter()
                    .filter_map(|dir| search((home.join(dir), ".exe"))),
            );
        }
    }
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

async fn probe_cli(command: &str) -> Value {
    #[cfg(windows)]
    let candidates = windows_candidates(command);
    #[cfg(not(windows))]
    let candidates: Vec<String> = vec![];
    let mut found = false;
    let fallback = candidates.is_empty().then(|| command.to_owned());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    for program in candidates.into_iter().chain(fallback) {
        let mut probe = tokio::process::Command::new(&program);
        let result =
            tokio::time::timeout_at(deadline, crate::drivers::output(probe.arg("--version"))).await;
        match result {
            Ok(Ok(out)) if out.status.success() => {
                let mut info =
                    json!({"installed":true,"version":String::from_utf8_lossy(&out.stdout).trim()});
                if std::path::Path::new(&program).is_absolute() {
                    info["path"] = program.into();
                }
                return info;
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return json!({"unknown":true}),
            _ => found = true,
        }
    }
    if found {
        json!({"unknown":true})
    } else {
        json!({"installed":false})
    }
}

fn builtins() -> Vec<Value> {
    vec![
        json!({"id":"claude","label":"Claude Agent","command":"claude","args":[]}),
        json!({"id":"codex","label":"Codex","command":"codex","args":["app-server"]}),
        json!({"id":"acp:agy","label":"Antigravity","command":"agy","args":["acp"]}),
        json!({"id":"acp:opencode","label":"OpenCode","command":"opencode","args":["acp"]}),
        json!({"id":"acp:gemini","label":"Gemini CLI","command":"gemini","args":["--experimental-acp"]}),
        json!({"id":"acp:qwen","label":"Qwen Code","command":"qwen","args":["--experimental-acp"]}),
        json!({"id":"acp:pi","label":"Pi","command":"pi-acp","args":[]}),
        json!({"id":"acp:dsh","label":"DSH","command":"dsh","args":["--profile","acp"]}),
    ]
}
#[derive(Default)]
struct Probe {
    result: Option<(Instant, Value)>,
    pending: Option<Arc<tokio::sync::Notify>>,
}
fn config_error(field: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("invalid agent configuration: {field}"),
    )
}
fn apply_settings(dst: &mut Value, src: &Value) -> std::io::Result<()> {
    let settings = src.as_object().ok_or_else(|| config_error("settings"))?;
    for key in ["maxLive", "idleMinutes", "phone"] {
        if let Some(v) = settings.get(key) {
            let valid = match key {
                "maxLive" => v
                    .as_u64()
                    .is_some_and(|n| n > 0 && usize::try_from(n).is_ok()),
                "idleMinutes" => v.is_u64(),
                _ => v.is_boolean(),
            };
            if !valid {
                return Err(config_error(key));
            }
            dst[key] = v.clone();
        }
    }
    Ok(())
}
pub struct Catalog {
    file: PathBuf,
    pub config: Value,
    probes: Arc<Mutex<HashMap<String, Probe>>>,
    mock: bool,
    keys: HashMap<String, String>,
    vault: Option<Arc<dsh_os::CredentialVault>>,
}
impl Catalog {
    pub fn new(dir: PathBuf, mock: bool) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("agents.json");
        let mut config = json!({"settings":{"maxLive":4,"idleMinutes":30,"phone":false},"custom":[],"defaults":{},"channels":[],"profiles":{}});
        if file.try_exists()? {
            let saved: Value = serde_json::from_slice(&std::fs::read(&file)?)?;
            let saved = saved
                .as_object()
                .ok_or_else(|| config_error("agents.json"))?;
            for (key, value) in saved {
                if key == "settings" {
                    apply_settings(&mut config["settings"], value)?;
                } else {
                    if (matches!(key.as_str(), "custom" | "channels") && !value.is_array())
                        || (matches!(key.as_str(), "defaults" | "profiles") && !value.is_object())
                    {
                        return Err(config_error(key));
                    }
                    config[key] = value.clone();
                }
            }
        }
        Ok(Self {
            file,
            config,
            probes: Default::default(),
            mock,
            keys: HashMap::new(),
            vault: None,
        })
    }
    pub(crate) fn import(&mut self, store: &dsh_storage::CoreStore) -> std::io::Result<()> {
        use dsh_storage::Table::*;
        let get = |table, name| store.get(table, name).map_err(std::io::Error::other);
        for name in ["settings.json", "session-settings.json"] {
            if let Some(settings) = get(Settings, name)? {
                apply_settings(&mut self.config["settings"], &settings)?;
            }
        }
        if let Some(Value::Array(mut agents)) = get(CustomAgents, "custom-acp.json")? {
            for row in &mut agents {
                row["id"] = format!("acp:{}", s(row, "key")).into();
            }
            self.config["custom"] = agents.into();
        }
        if let Some(channels) = get(ChannelRegistry, "model-channels.json")? {
            self.config["channels"] = channels["channels"].clone();
        }
        if let Some(defaults) = get(PeerDefaults, "hive/defaults.json")? {
            self.config["defaults"] = defaults;
        }
        Ok(())
    }
    pub fn set_vault(&mut self, vault: Arc<dsh_os::CredentialVault>) {
        self.vault = Some(vault)
    }
    fn credential(&self, id: &str) -> Result<String, crate::ChannelError> {
        if let Some(text) = self.keys.get(id) {
            return Ok(text.clone());
        }
        if let Some(vault) = &self.vault
            && let Some(bytes) = vault.load(&format!("dsh-go-channel-{id}"))?
        {
            return String::from_utf8(bytes.to_vec()).map_err(failed);
        }
        Err(err(
            "api-key-unavailable",
            "profile has no key in this host vault",
        ))
    }
    pub(crate) fn launch_spec(
        &self,
        backend: &str,
        cwd: PathBuf,
        resume: Option<String>,
    ) -> Result<Spec, crate::ChannelError> {
        let mut spec = self.spec(backend, cwd, resume)?;
        let (key_name, url_name, protocol) = match backend {
            "claude" => ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "anthropic"),
            "codex" => ("OPENAI_API_KEY", "OPENAI_BASE_URL", "responses"),
            "acp:agy" => ("GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL", "gemini"),
            _ => return Ok(spec),
        };
        let profile = &self.config["profiles"][backend];
        let active = self.config["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| {
                c["uses"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|b| b == backend))
            });
        let (id, url) = if let Some(c) = active {
            (s(c, "id"), s(&c["endpoints"], protocol))
        } else if let Some(p) = profile["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["id"] == profile["active"])
        {
            (s(p, "id"), s(p, "url"))
        } else {
            return Ok(spec);
        };
        spec.environment
            .insert(key_name.into(), self.credential(id)?);
        if !url.is_empty() {
            spec.environment.insert(url_name.into(), url.into());
        }
        Ok(spec)
    }
    fn all(&self) -> Vec<Value> {
        let mut all = builtins();
        if self.mock {
            all.push(json!({"id":"mock","label":"Mock","command":"mock","args":[]}))
        }
        all.extend(self.config["custom"].as_array().unwrap().clone());
        all
    }
    pub fn spec(
        &self,
        id: &str,
        cwd: PathBuf,
        resume: Option<String>,
    ) -> Result<Spec, crate::ChannelError> {
        // Sessions saved by the standalone desktop used the unprefixed id.
        let key = if id == "dsh" { "acp:dsh" } else { id };
        let row = self
            .all()
            .into_iter()
            .find(|a| a["id"] == key)
            .ok_or_else(|| err("unknown-backend", format!("unknown backend {id}")))?;
        Ok(Spec {
            backend: id.into(),
            program: self
                .probes
                .lock()
                .map_err(failed)?
                .get(key)
                .and_then(|probe| probe.result.as_ref())
                .and_then(|(_, info)| info["path"].as_str())
                .map_or_else(|| resolve_command(s(&row, "command")), str::to_owned),
            args: serde_json::from_value(row["args"].clone()).map_err(failed)?,
            cwd,
            resume,
            mode: None,
            mcp: None,
            environment: Default::default(),
        })
    }
    pub fn list(&self, m: &Value) -> Reply {
        self.list_with_probes(m, None)
    }
    pub(crate) fn list_with_probes(
        &self,
        m: &Value,
        mut wait: Option<&mut Vec<tokio::sync::futures::OwnedNotified>>,
    ) -> Reply {
        if let Some(only) = m.get("only")
            && !only.as_array().is_some_and(|a| {
                a.iter()
                    .all(|id| id.as_str().is_some_and(|i| !i.is_empty() && i.len() <= 128))
            })
        {
            return Err(bad("only must be an array of backend ids"));
        }
        let mut rows = vec![];
        for agent in self.all() {
            let id = s(&agent, "id");
            let acp = id.starts_with("acp:");
            let mut row = json!({"id":id,"label":agent["label"],"kind":if acp{"acp"}else{"native"},"unknown":true,"resumable":!acp});
            if id.starts_with("acp:custom-") {
                row["custom"] = true.into()
            }
            if matches!(id, "claude" | "acp:pi") {
                row["loginInSession"] = false.into()
            }
            if id == "mock" {
                row.as_object_mut().unwrap().remove("unknown");
                row["installed"] = true.into();
                rows.push(row);
                continue;
            }
            let mut probes = self.probes.lock().unwrap();
            let probe = probes.entry(id.into()).or_default();
            if let Some((_, result)) = &probe.result {
                row.as_object_mut().unwrap().remove("unknown");
                row["resumable"] = (!acp || result["installed"] == true).into();
                row.as_object_mut()
                    .unwrap()
                    .extend(result.as_object().unwrap().clone())
            }
            if row["installed"] == false
                && let Some(version) = crate::install::offered_version(id)
            {
                row["install"] = json!({"kind":"npm-global","version":version});
            }
            let selected = m["only"]
                .as_array()
                .is_none_or(|a| a.contains(&agent["id"]));
            if probe.pending.is_none()
                && selected
                && (m["refresh"] == true
                    || probe
                        .result
                        .as_ref()
                        .is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(30)))
            {
                let done = Arc::new(tokio::sync::Notify::new());
                probe.pending = Some(done.clone());
                let id = id.to_owned();
                let probes = self.probes.clone();
                tokio::spawn(async move {
                    let info = probe_cli(s(&agent, "command")).await;
                    probes.lock().unwrap().insert(
                        id,
                        Probe {
                            result: Some((Instant::now(), info)),
                            pending: None,
                        },
                    );
                    done.notify_waiters();
                });
            }
            if selected && let (Some(wait), Some(done)) = (&mut wait, &probe.pending) {
                wait.push(done.clone().notified_owned());
            }
            row["checking"] = probe.pending.is_some().into();
            rows.push(row)
        }
        Ok(rows.into())
    }
    pub fn change(&mut self, op: AgentOp, m: &Value) -> Reply {
        use AgentOp::*;
        let mut next = self.config.clone();
        let mut secrets = self.keys.clone();
        let backend = s(m, "backend");
        let reply = match op {
            Settings => {
                for k in ["maxLive", "idleMinutes"] {
                    if let Some(v) = m.get(k) {
                        next["settings"][k] = v.clone()
                    }
                }
                next["settings"].clone()
            }
            PeerDefaults => {
                for (agent, values) in m["defaults"].as_object().unwrap() {
                    if values.is_object() {
                        let mut defaults = json!({});
                        for k in ["mode", "model", "effort"] {
                            if !s(values, k).is_empty() && s(values, k).len() <= 512 {
                                defaults[k] = values[k].clone()
                            }
                        }
                        next["defaults"][agent] = defaults
                    }
                }
                json!({})
            }
            CustomAgents => json!({"agents":next["custom"]}),
            CustomAgentAdd => {
                let a = &m["agent"];
                if ["label", "command"]
                    .iter()
                    .any(|k| s(a, k).trim().is_empty() || s(a, k).contains('\0'))
                    || !a["args"].as_array().is_some_and(|args| {
                        args.iter()
                            .all(|v| v.as_str().is_some_and(|s| !s.contains('\0')))
                    })
                {
                    return Err(bad(
                        "an agent needs a label, a command and an array of arguments",
                    ));
                }
                let row = json!({"id":format!("acp:custom-{}",uid()),"command":a["command"],"args":a["args"],"label":s(a,"label").chars().take(128).collect::<String>()});
                next["custom"].as_array_mut().unwrap().push(row.clone());
                row
            }
            CustomAgentRemove => {
                let list = next["custom"].as_array_mut().unwrap();
                let idx = list
                    .iter()
                    .position(|a| a["id"] == backend)
                    .ok_or_else(|| err("unknown-backend", "no such custom agent"))?;
                list.remove(idx);
                json!({})
            }
            ApiKeys | ApiKeySave | ApiKeyUse | ApiKeyRemove => {
                if !TARGETS.contains(&backend) {
                    return Err(err(
                        "unsupported",
                        format!("{backend} takes no API key here"),
                    ));
                }
                let p = &mut next["profiles"][backend];
                if p.is_null() {
                    *p = json!({"backend":backend,"active":null,"keys":[]})
                }
                let id = &m["keyId"];
                match op {
                    ApiKeySave => {
                        let name = s(m, "name").trim();
                        if name.is_empty() {
                            return Err(bad("name is required"));
                        }
                        if let Some(url) = m["baseUrl"].as_str().filter(|url| !url.is_empty()) {
                            check_url(url)?;
                        }
                        let id = format!("{backend}-{}", uid());
                        let tail = keep(&mut secrets, &id, s(m, "key"))?;
                        p["keys"].as_array_mut().unwrap().push(json!({"id":id,"name":name,"keyTail":tail,"url":m["baseUrl"],"model":m["model"]}));
                        p["active"] = id.into()
                    }
                    ApiKeyUse if id.is_null() => p["active"] = Value::Null,
                    ApiKeyUse | ApiKeyRemove => {
                        let pos = p["keys"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .position(|v| &v["id"] == id)
                            .ok_or_else(|| err("unknown-api-key", "no such API key"))?;
                        if op == ApiKeyUse {
                            p["active"] = id.clone()
                        } else {
                            p["keys"].as_array_mut().unwrap().remove(pos);
                            if &p["active"] == id {
                                p["active"] = Value::Null
                            }
                            secrets.remove(s(m, "keyId"));
                        }
                    }
                    _ => {}
                }
                p.clone()
            }
            Channels => {
                json!({"channels":next["channels"],"targets":TARGETS.map(|id|json!({"backend":id,"label":id,"installed":self.probes.lock().unwrap().get(id).and_then(|p|p.result.as_ref()).is_some_and(|(_,v)|v["installed"]==true),"mode":if id=="acp:pi"{"many"}else{"one"},"account":"unknown"}))})
            }
            ChannelSave | ChannelUse | ChannelRemove | ChannelDsh => {
                let list = next["channels"].as_array_mut().unwrap();
                let idx = if let Some(id) = m.get("channelId") {
                    list.iter()
                        .position(|c| &c["id"] == id)
                        .ok_or_else(|| err("unknown-channel", "no such channel on this host"))?
                } else {
                    list.push(json!({"id":uid(),"uses":[]}));
                    list.len() - 1
                };
                let id = s(&list[idx], "id").to_owned();
                match op {
                    ChannelSave => {
                        let c = &mut list[idx];
                        if s(m, "name").trim().is_empty()
                            || !m["endpoints"].is_object()
                            || !m["models"].is_array()
                        {
                            return Err(bad("name, endpoints and models are required"));
                        }
                        for url in m["endpoints"].as_object().unwrap().values() {
                            check_url(url.as_str().ok_or_else(|| bad("endpoint must be a URL"))?)?;
                        }
                        for key in ["name", "endpoints", "models", "piProvider"] {
                            if let Some(v) = m.get(key) {
                                c[key] = v.clone()
                            }
                        }
                        if m.get("key").is_some() || m.get("channelId").is_none() {
                            c["keyTail"] = keep(&mut secrets, &id, s(m, "key"))?.into()
                        }
                        c["fits"] = json!(
                            TARGETS
                                .into_iter()
                                .filter(|b| match *b {
                                    "claude" => c["endpoints"].get("anthropic").is_some(),
                                    "codex" => c["endpoints"].get("responses").is_some(),
                                    "acp:agy" => c["endpoints"].get("gemini").is_some(),
                                    _ =>
                                        !c["models"].as_array().unwrap().is_empty()
                                            || c.get("piProvider").is_some(),
                                })
                                .collect::<Vec<_>>()
                        )
                    }
                    ChannelUse => {
                        if !TARGETS.contains(&backend) {
                            return Err(bad("unknown channel backend"));
                        }
                        if m["on"] == true
                            && !list[idx]["fits"]
                                .as_array()
                                .unwrap()
                                .contains(&m["backend"])
                        {
                            return Err(err("channel-unfit", "incompatible backend"));
                        }
                        for (i, c) in list.iter_mut().enumerate() {
                            if idx == i || (backend != "acp:pi" && m["on"] == true) {
                                c["uses"].as_array_mut().unwrap().retain(|v| v != backend)
                            }
                        }
                        if m["on"] == true {
                            list[idx]["uses"]
                                .as_array_mut()
                                .unwrap()
                                .push(backend.into())
                        }
                    }
                    ChannelDsh => {
                        if m["route"].is_null() {
                            list[idx].as_object_mut().unwrap().remove("dsh");
                        } else {
                            list[idx]["dsh"] = m["route"].clone()
                        }
                    }
                    _ => {
                        list.remove(idx);
                        secrets.remove(&id);
                    }
                }
                if op == ChannelRemove {
                    json!({})
                } else {
                    json!({"channel":list[idx]})
                }
            }
            _ => return Err(bad("not a catalog operation")),
        };
        if let Some(vault) = &self.vault {
            for (id, key) in &secrets {
                if self.keys.get(id) != Some(key) {
                    vault.store(&format!("dsh-go-channel-{id}"), key.as_bytes())?
                }
            }
            let removed = match op {
                ChannelRemove => m["channelId"].as_str(),
                ApiKeyRemove => m["keyId"].as_str(),
                _ => None,
            };
            if let Some(id) = removed {
                vault.remove(&format!("dsh-go-channel-{id}"))?
            }
        }
        if next != self.config {
            save(&self.file, next.to_string().as_bytes())?;
            self.config = next
        }
        self.keys = secrets;
        Ok(reply)
    }
    pub fn model_source(&self, m: &Value) -> Reply {
        let mut source = json!({});
        if let Some(id) = m.get("channelId") {
            source = self.config["channels"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| &c["id"] == id)
                .ok_or_else(|| err("unknown-channel", "no such channel on this host"))?
                .clone();
            if m.get("key").is_none() {
                source["key"] = self.credential(s(m, "channelId"))?.into()
            }
        }
        for k in ["endpoints", "key"] {
            if let Some(v) = m.get(k) {
                source[k] = v.clone()
            }
        }
        Ok(source)
    }
}
fn keep(
    store: &mut HashMap<String, String>,
    id: &str,
    key: &str,
) -> Result<String, crate::ChannelError> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(err(
            "api-key-invalid",
            "an API key is printable ASCII without spaces",
        ));
    }
    store.insert(id.into(), key.to_owned());
    Ok(key[key.len().saturating_sub(4)..].to_owned())
}
fn check_url(raw: &str) -> Result<(), crate::ChannelError> {
    let url =
        reqwest::Url::parse(raw).map_err(|_| err("api-key-url-invalid", "invalid base URL"))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || url.scheme() == "http" && local)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(err(
            "api-key-url-invalid",
            "the base URL must be https (http only for localhost), without credentials, query or fragment",
        ));
    }
    Ok(())
}
pub async fn models(m: Value) -> Reply {
    let endpoints = m["endpoints"]
        .as_object()
        .ok_or_else(|| bad("endpoints are required"))?;
    let (protocol, base) = endpoints
        .iter()
        .next()
        .ok_or_else(|| err("models-unavailable", "no address to ask"))?;
    check_url(base.as_str().unwrap_or(""))?;
    let url = format!(
        "{}/models",
        base.as_str().unwrap_or("").trim_end_matches('/')
    );
    let mut req = reqwest::Client::new().get(url);
    let key = s(&m, "key");
    req = match protocol.as_str() {
        "anthropic" => req
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        "gemini" => req.header("x-goog-api-key", key),
        _ => req.bearer_auth(key),
    };
    let error = |e| err("models-unavailable", e);
    let body: Value = req
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(error)?
        .json()
        .await
        .map_err(error)?;
    let list = body
        .get("data")
        .unwrap_or(&body["models"])
        .as_array()
        .ok_or_else(|| err("models-unavailable", "no models"))?;
    Ok(
        json!({"models":list.iter().filter_map(|m|m.get("id").or_else(||m.get("name"))).collect::<Vec<_>>()}),
    )
}
