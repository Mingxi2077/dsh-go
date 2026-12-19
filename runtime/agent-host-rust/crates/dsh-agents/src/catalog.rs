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
    if let Some(path) = windows_candidates(command, &crate::cli_env::current())
        .into_iter()
        .next()
    {
        return path;
    }
    command.to_owned()
}

#[cfg(windows)]
fn windows_candidates(command: &str, vars: &crate::cli_env::Environment) -> Vec<String> {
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
    if let Some(path) = vars.get("PATH") {
        for dir in env::split_paths(path) {
            candidates.extend(
                suffixes
                    .iter()
                    .filter_map(|suffix| search((dir.clone(), suffix))),
            );
        }
    }
    if !explicit_extension {
        if command.eq_ignore_ascii_case("codex")
            && let Some(latest) = vars
                .get("LOCALAPPDATA")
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
            vars.get("APPDATA")
                .and_then(|p| search((PathBuf::from(p).join("npm"), ".cmd"))),
        );
        if let Some(home) = vars.get("USERPROFILE").map(PathBuf::from) {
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

fn candidates(command: &str, custom: bool, vars: &crate::cli_env::Environment) -> Vec<String> {
    let path = std::path::Path::new(command);
    if custom || path.components().count() > 1 {
        return path
            .is_file()
            .then(|| command.to_owned())
            .into_iter()
            .collect();
    }
    #[cfg(windows)]
    {
        windows_candidates(command, vars)
    }
    #[cfg(not(windows))]
    {
        let _ = vars;
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|p| p.join(command))
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }
}
struct Scan {
    id: String,
    command: String,
    custom: bool,
    fast: bool,
    vars: crate::cli_env::Environment,
}
impl Scan {
    async fn run(self) -> (String, Value) {
        let info = self.detect().await;
        (self.id, info)
    }
    async fn detect(&self) -> Value {
        let programs = candidates(&self.command, self.custom, &self.vars);
        let Some(first) = programs.first() else {
            if self.custom {
                let msg = format!("Configured executable not found: {}", self.command);
                return json!({"installed":false,"cliFound":false,"status":"broken","executablePath":self.command,"source":"override","offPath":false,"diagnostic":msg,"hint":msg});
            }
            return json!({"installed":false,"cliFound":false,"status":"not-installed"});
        };
        let mut info = json!({"installed":false,"cliFound":true,"status":"checking","executablePath":first,"source":if self.custom{"override"}else{"path"},"offPath":false});
        if self.fast {
            return info;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        for program in programs {
            let mut probe = tokio::process::Command::new(&program);
            probe.envs(&self.vars).arg("--version");
            match tokio::time::timeout_at(deadline, crate::drivers::output(&mut probe)).await {
                Ok(Ok(out)) if out.status.success() => {
                    info["installed"] = true.into();
                    info["status"] = "ready".into();
                    info["version"] = String::from_utf8_lossy(&out.stdout).trim().into();
                    info["executablePath"] = program.clone().into();
                    info["path"] = program.into();
                    return info;
                }
                Ok(Ok(out)) => {
                    info["diagnostic"] = format!("--version exited with {}", out.status).into()
                }
                Ok(Err(e)) => info["diagnostic"] = e.to_string().into(),
                Err(_) => {
                    info["diagnostic"] = "--version timed out".into();
                    break;
                }
            }
        }
        info["status"] = "broken".into();
        info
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
    generation: u64,
}
fn config_error(field: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("invalid agent configuration: {field}"),
    )
}
fn apply_settings(dst: &mut Value, src: &Value) -> std::io::Result<()> {
    let settings = src.as_object().ok_or_else(|| config_error("settings"))?;
    for key in ["maxLive", "idleMinutes", "phone", "scanWsl"] {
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
    paths: Mutex<crate::cli_paths::CliPaths>,
    pub(crate) agy: Option<&'static str>,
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
        let mut config = json!({"settings":{"maxLive":4,"idleMinutes":30,"phone":false,"scanWsl":true},"custom":[],"defaults":{},"channels":[],"profiles":{}});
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
            paths: Mutex::new(crate::cli_paths::CliPaths::new(&dir)),
            agy: None,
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
        let profile = &self.config["profiles"][backend];
        let active = self.config["channels"]
            .as_array()
            .expect("validated channels")
            .iter()
            .find(|c| {
                c["uses"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|b| b == backend))
            });
        if let Some(c) = active {
            if c["transport"] == "gateway" {
                return Ok(spec);
            }
            if backend.starts_with("acp:") && backend != "acp:pi" {
                crate::acp_env::apply(
                    &mut spec,
                    &self.file.with_file_name("."),
                    c,
                    &self.credential(s(c, "id"))?,
                )?;
                return Ok(spec);
            }
        }
        let (key_name, url_name, protocol) = match backend {
            "claude" => ("ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "anthropic"),
            "codex" => ("OPENAI_API_KEY", "OPENAI_BASE_URL", "responses"),
            "acp:agy" => ("GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL", "gemini"),
            _ => return Ok(spec),
        };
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
    pub(crate) fn label(&self, id: &str) -> Option<Value> {
        self.all()
            .into_iter()
            .find(|a| a["id"] == id)
            .map(|a| a["label"].clone())
    }
    fn all(&self) -> Vec<Value> {
        let mut all = builtins();
        if self.mock {
            all.push(json!({"id":"mock","label":"Mock","command":"mock","args":[]}))
        }
        all.extend(
            self.config["custom"]
                .as_array()
                .expect("validated custom agents")
                .clone(),
        );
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
            program: if let Some(program) = self.override_path(key)? {
                program
            } else {
                self.probes
                    .lock()
                    .map_err(failed)?
                    .get(key)
                    .and_then(|probe| probe.result.as_ref())
                    .and_then(|(_, info)| info["path"].as_str())
                    .map_or_else(|| resolve_command(s(&row, "command")), str::to_owned)
            },
            args: serde_json::from_value(row["args"].clone()).map_err(failed)?,
            cwd,
            resume,
            mode: None,
            mcp: None,
            environment: crate::cli_env::current(),
        })
    }
    pub(crate) fn override_path(&self, id: &str) -> Result<Option<String>, crate::ChannelError> {
        Ok(self
            .paths
            .lock()
            .map_err(failed)?
            .entries()?
            .get(id)
            .cloned())
    }
    pub(crate) fn set_path(&mut self, id: &str, raw: &Value) -> Reply {
        if self.label(id).is_none() {
            return Err(err("unknown-backend", format!("unknown backend {id}")));
        }
        let path = self.paths.lock().map_err(failed)?.set(id, raw)?;
        if id == "acp:agy" {
            self.agy = None;
        }
        let mut probes = self.probes.lock().map_err(failed)?;
        let probe = probes.entry(id.into()).or_default();
        probe.result = None;
        probe.generation += 1;
        Ok(json!(path))
    }
    pub fn list(&self, m: &Value) -> Reply {
        Ok(self.plan(m)?.rows.into())
    }
    pub(crate) fn plan(&self, m: &Value) -> Result<Plan, crate::ChannelError> {
        if let Some(only) = m.get("only")
            && !only.as_array().is_some_and(|a| {
                a.iter().all(|id| {
                    id.as_str()
                        .is_some_and(|i| !i.is_empty() && i.encode_utf16().count() <= 128)
                })
            })
        {
            return Err(bad("only must be an array of backend ids"));
        }
        let fast = m["mode"] == "fast";
        let paths = self.paths.lock().map_err(failed)?.entries()?.clone();
        let vars = crate::cli_env::current();
        let mut rows = Vec::new();
        let mut jobs = Vec::new();
        let mut probes = self.probes.lock().map_err(failed)?;
        for agent in self.all() {
            let id = s(&agent, "id");
            let acp = id.starts_with("acp:");
            let mut row = json!({"id":id,"label":agent["label"],"kind":if acp{"acp"}else{"native"},"resumable":!acp,"checking":false});
            if id.starts_with("acp:custom-") {
                row["custom"] = true.into()
            }
            if matches!(id, "claude" | "acp:pi") {
                row["loginInSession"] = false.into()
            }
            let custom = paths.get(id);
            if let Some(path) = custom {
                row["overridePath"] = path.clone().into();
            }
            let probe = probes.entry(id.into()).or_default();
            let selected = m["only"]
                .as_array()
                .is_none_or(|a| a.contains(&agent["id"]));
            if id == "mock" && custom.is_none() {
                row["installed"] = true.into();
                row["status"] = "ready".into()
            } else if selected
                && (m["refresh"] == true
                    || probe
                        .result
                        .as_ref()
                        .is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(30)))
            {
                if !fast {
                    probe.generation += 1;
                }
                jobs.push((
                    rows.len(),
                    probe.generation,
                    Scan {
                        id: id.into(),
                        command: custom
                            .cloned()
                            .unwrap_or_else(|| s(&agent, "command").into()),
                        custom: custom.is_some(),
                        fast,
                        vars: vars.clone(),
                    },
                ));
            } else if let Some((_, info)) = &probe.result {
                enrich(&mut row, info)
            } else {
                row["unknown"] = true.into();
            }
            rows.push(row);
        }
        Ok(Plan {
            rows,
            jobs,
            probes: self.probes.clone(),
            root: self.file.with_file_name("."),
            agy: self.agy,
            vars,
            enabled: self.config["settings"]["scanWsl"] == true,
            fast,
        })
    }
    pub fn change(&mut self, op: AgentOp, m: &Value) -> Reply {
        use AgentOp::*;
        let mut next = self.config.clone();
        let mut secrets = self.keys.clone();
        let backend = s(m, "backend");
        let reply = match op {
            Settings => {
                for k in ["maxLive", "idleMinutes", "scanWsl"] {
                    if let Some(v) = m.get(k) {
                        next["settings"][k] = v.clone()
                    }
                }
                next["settings"].clone()
            }
            PeerDefaults => {
                for (agent, values) in m["defaults"].as_object().expect("validated peer defaults") {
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
                next["custom"]
                    .as_array_mut()
                    .expect("validated custom agents")
                    .push(row.clone());
                row
            }
            CustomAgentRemove => {
                let list = next["custom"]
                    .as_array_mut()
                    .expect("validated custom agents");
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
                        p["keys"].as_array_mut().ok_or_else(|| config_error("profile keys"))?.push(json!({"id":id,"name":name,"keyTail":tail,"url":m["baseUrl"],"model":m["model"]}));
                        p["active"] = id.into()
                    }
                    ApiKeyUse if id.is_null() => p["active"] = Value::Null,
                    ApiKeyUse | ApiKeyRemove => {
                        let pos = p["keys"]
                            .as_array()
                            .ok_or_else(|| config_error("profile keys"))?
                            .iter()
                            .position(|v| &v["id"] == id)
                            .ok_or_else(|| err("unknown-api-key", "no such API key"))?;
                        if op == ApiKeyUse {
                            p["active"] = id.clone()
                        } else {
                            p["keys"]
                                .as_array_mut()
                                .ok_or_else(|| config_error("profile keys"))?
                                .remove(pos);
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
            _ => return Err(bad("not a catalog operation")),
        };
        if let Some(vault) = &self.vault {
            for (id, key) in &secrets {
                if self.keys.get(id) != Some(key) {
                    vault.store(&format!("dsh-go-channel-{id}"), key.as_bytes())?
                }
            }
            let removed = match op {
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
fn enrich(row: &mut Value, info: &Value) {
    if let Some(fields) = info.as_object() {
        for (k, v) in fields {
            row[k] = v.clone()
        }
    }
    row["checking"] = (info["status"] == "checking").into();
    row["resumable"] = (row["kind"] != "acp" || info["installed"] == true).into();
    if info["installed"] == false
        && info["status"] != "checking"
        && let Some(version) = crate::install::offered_version(s(row, "id"))
    {
        row["install"] = json!({"kind":"npm-global","version":version});
    }
}
pub(crate) struct Plan {
    rows: Vec<Value>,
    jobs: Vec<(usize, u64, Scan)>,
    probes: Arc<Mutex<HashMap<String, Probe>>>,
    root: PathBuf,
    agy: Option<&'static str>,
    vars: crate::cli_env::Environment,
    pub enabled: bool,
    fast: bool,
}
impl Plan {
    pub async fn run(mut self) -> Result<Vec<Value>, crate::ChannelError> {
        let mut pending = tokio::task::JoinSet::new();
        for (index, generation, job) in self.jobs {
            pending.spawn(async move { (index, generation, job.run().await) });
        }
        for row in &mut self.rows {
            row["oauth"] =
                crate::oauth_detect::detect(s(row, "id"), &self.root, &self.vars, self.agy).into();
        }
        while let Some(result) = pending.join_next().await {
            let (index, generation, (id, info)) = result.map_err(failed)?;
            enrich(&mut self.rows[index], &info);
            if !self.fast
                && let Some(probe) = self.probes.lock().map_err(failed)?.get_mut(&id)
                && probe.generation == generation
            {
                probe.result = Some((Instant::now(), info));
            }
        }
        Ok(self.rows)
    }
}

#[cfg(test)]
mod v212_settings_tests {
    use super::*;

    #[test]
    fn scan_wsl_setting_is_persisted() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut catalog = Catalog::new(root.path().to_path_buf(), true)?;
        assert_eq!(catalog.config["settings"]["scanWsl"], true);
        catalog.change(AgentOp::Settings, &json!({"scanWsl":false}))?;
        drop(catalog);
        let restored = Catalog::new(root.path().to_path_buf(), true)?;
        assert_eq!(restored.config["settings"]["scanWsl"], false);
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod windows_path_tests {
    use super::*;

    #[test]
    fn cli_candidates_use_the_refreshed_environment_map() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let local = root.path().join("local");
        let appdata = root.path().join("roaming");
        let profile = root.path().join("profile");
        let codex = local.join("OpenAI/Codex/bin/v2.4.0");
        let npm = appdata.join("npm");
        let cargo = profile.join(".cargo/bin");
        std::fs::create_dir_all(&codex)?;
        std::fs::create_dir_all(&npm)?;
        std::fs::create_dir_all(&cargo)?;
        std::fs::write(codex.join("codex.exe"), b"fixture")?;
        std::fs::write(npm.join("codex.cmd"), b"fixture")?;
        std::fs::write(cargo.join("claude.exe"), b"fixture")?;
        let vars = crate::cli_env::Environment::from([
            ("LOCALAPPDATA".into(), local.to_string_lossy().into_owned()),
            ("APPDATA".into(), appdata.to_string_lossy().into_owned()),
            ("USERPROFILE".into(), profile.to_string_lossy().into_owned()),
        ]);
        let codex_candidates = windows_candidates("codex", &vars);
        let expected_codex = std::fs::canonicalize(codex.join("codex.exe"))?;
        assert!(codex_candidates.iter().any(|candidate| {
            std::fs::canonicalize(candidate).ok().as_ref() == Some(&expected_codex)
        }));
        let expected_npm = std::fs::canonicalize(npm.join("codex.cmd"))?;
        assert!(codex_candidates.iter().any(|candidate| {
            std::fs::canonicalize(candidate).ok().as_ref() == Some(&expected_npm)
        }));
        let expected_claude = std::fs::canonicalize(cargo.join("claude.exe"))?;
        assert!(windows_candidates("claude", &vars).iter().any(|candidate| {
            std::fs::canonicalize(candidate).ok().as_ref() == Some(&expected_claude)
        }));
        Ok(())
    }
}
