//! Standalone channel registry. The host supplies backend detection and live-session counts.
use crate::{
    ChannelError, Reply, bad,
    channel_gateway::{self as gw, ChannelGateway, Route},
    err, failed,
    files::save,
    gateway_translate::Protocol,
    s,
};
use Protocol::{Anthropic as A, Gemini as G, OpenAi as C, Responses as R};
use dsh_os::CredentialVault;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const TARGETS: [&str; 7] = [
    "claude",
    "codex",
    "acp:agy",
    "acp:pi",
    "acp:gemini",
    "acp:opencode",
    "acp:qwen",
];
const SLOTS: [(&str, &str); 6] = [
    ("default", "ANTHROPIC_MODEL"),
    ("opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"),
    ("sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"),
    ("haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
    ("fast", "ANTHROPIC_DEFAULT_FABLE_MODEL"),
    ("subagent", "CLAUDE_CODE_SUBAGENT_MODEL"),
];
const REGISTRY: &str = "dsh-model-channels-v212";
const PI: &str = "acp:pi";
fn native(backend: &str) -> Option<Protocol> {
    match backend {
        "claude" => Some(A),
        "codex" => Some(R),
        "acp:agy" | "acp:gemini" => Some(G),
        "acp:qwen" => Some(C),
        _ => None,
    }
}
fn checked(v: &Value, max: usize) -> Option<&str> {
    v.as_str()
        .filter(|t| t.encode_utf16().count() <= max)
        .map(str::trim)
        .filter(|t| !t.is_empty())
}
fn optional_id(v: &Value) -> Result<Option<&str>, ChannelError> {
    v.get("channelId")
        .map(|id| checked(id, 128).ok_or_else(|| bad("channelId is required")))
        .transpose()
}
fn checked_key(b: &Value) -> Result<Option<&str>, ChannelError> {
    let Some(key) = b.get("key") else {
        return Ok(None);
    };
    let key = checked(key, 8192).ok_or_else(|| bad("key must not be empty"))?;
    if !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(err(
            "api-key-invalid",
            "an API key is printable ASCII without spaces",
        ));
    }
    Ok(Some(key))
}
fn address(v: &Value, allow_empty: bool, lan: bool) -> Result<String, ChannelError> {
    let invalid = || {
        err(
            "api-key-url-invalid",
            "the base URL must be https (http only for localhost), without credentials, query or fragment",
        )
    };
    let raw = v
        .as_str()
        .filter(|s| s.encode_utf16().count() <= 2048)
        .ok_or_else(|| bad("baseUrl must be a string"))?
        .trim();
    if allow_empty && raw.is_empty() {
        return Ok(String::new());
    }
    let u = reqwest::Url::parse(raw).map_err(|_| invalid())?;
    let host = u.host_str().ok_or_else(invalid)?;
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        || lan
            && (host.ends_with(".local")
                || host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_private()));
    if !(u.scheme() == "https" || u.scheme() == "http" && local)
        || !u.username().is_empty()
        || u.password().is_some()
        || raw.contains(['?', '#', '\\'])
        || raw.chars().any(char::is_whitespace)
        || raw.split('/').any(|seg| {
            let d = percent_encoding::percent_decode_str(seg).decode_utf8_lossy();
            matches!(d.as_ref(), "." | "..")
                || d.contains(['/', '\\'])
                || d.chars().any(char::is_control)
        })
    {
        return Err(invalid());
    }
    Ok(u.as_str().trim_end_matches('/').into())
}
fn endpoints(v: &Value, gateway: bool) -> Reply {
    let obj = v
        .as_object()
        .ok_or_else(|| bad("endpoints maps anthropic, openai, responses, gemini to an address"))?;
    let mut fields = json!({});
    for (k, url) in obj {
        let p = Protocol::parse(k)?;
        fields[k] = address(url, gateway || p == G, gateway)?.into()
    }
    Ok(fields)
}
fn authentication(v: &Value) -> Result<&str, ChannelError> {
    match v.get("authHeader") {
        None => Ok("auto"),
        Some(a) => a
            .as_str()
            .filter(|t| matches!(*t, "auto" | "x-api-key" | "x-goog-api-key" | "bearer"))
            .ok_or_else(|| {
                bad("authHeader must be one of auto, bearer, x-api-key, x-goog-api-key")
            }),
    }
}
fn mapping(v: &Value, name: &str) -> Reply {
    let Some(raw) = v.get(name) else {
        return Ok(json!({}));
    };
    let map = raw
        .as_object()
        .ok_or_else(|| bad(format!("{name} must be an object")))?;
    if map.len() > 32 {
        return Err(bad(format!("{name} may have at most 32 entries")));
    }
    for (k, val) in map {
        let valid = if name == "headers" {
            k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                && val
                    .as_str()
                    .is_some_and(|t| t.len() <= 2048 && t.bytes().all(|b| (32..127).contains(&b)))
        } else {
            !k.starts_with(|c: char| c.is_ascii_digit())
                && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                && val
                    .as_str()
                    .is_some_and(|t| t.encode_utf16().count() <= 4096 && !t.contains('\0'))
        };
        if k.is_empty() || k.len() > 128 || !valid {
            return Err(bad(if name == "headers" {
                "headers must map valid header names to printable ASCII values"
            } else {
                "extraEnv must map valid environment variable names to strings"
            }));
        }
    }
    Ok(raw.clone())
}
fn list(
    v: &Value,
    k: &str,
    max: usize,
    len: usize,
    msg: &str,
) -> Result<Vec<String>, ChannelError> {
    let Some(raw) = v.get(k) else {
        return Ok(vec![]);
    };
    if k == "models" && raw.is_null() {
        return Ok(vec![]);
    }
    let items = raw
        .as_array()
        .filter(|a| a.len() <= max)
        .ok_or_else(|| bad(msg))?;
    let mut out = vec![];
    let mut seen = BTreeSet::new();
    for item in items {
        let text = checked(item, len).ok_or_else(|| bad(msg))?;
        if seen.insert(text) {
            out.push(text.into())
        }
    }
    Ok(out)
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Channel {
    pub fields: Value,
    pub key: String,
    models: Vec<String>,
    uses: BTreeSet<String>,
}
impl Channel {
    pub fn id(&self) -> &str {
        s(&self.fields, "id")
    }
    pub fn models(&self) -> &[String] {
        &self.models
    }
    fn gateway(&self) -> bool {
        self.fields["transport"] == "gateway"
    }
    fn primary(&self) -> Option<&str> {
        self.fields["modelSlots"]["default"]
            .as_str()
            .or_else(|| self.models.first().map(String::as_str))
    }
    fn fits(&self, b: &str) -> bool {
        let ep = &self.fields["endpoints"];
        let any = ep.as_object().is_some_and(|m| !m.is_empty());
        if b == PI {
            return (!self.gateway() && self.fields["piProvider"].is_string())
                || any && self.primary().is_some();
        }
        if !self.gateway()
            && let Some(p) = native(b)
        {
            return ep.get(p.name()).is_some();
        }
        any
    }
    fn view(&self, targets: &[String]) -> Value {
        let mut v = self.fields.clone();
        v["models"] = json!(self.models);
        v["keyTail"] = match self.key.len() {
            0 => "",
            1..=4 => "••••",
            n => &self.key[n - 4..],
        }
        .into();
        if self.key.is_empty() {
            v["hasKey"] = false.into()
        }
        v["fits"] = json!(targets.iter().filter(|b| self.fits(b)).collect::<Vec<_>>());
        v["uses"] = json!(
            targets
                .iter()
                .filter(|b| self.uses.contains(*b))
                .collect::<Vec<_>>()
        );
        v
    }
    fn read(raw: &Value, all: &[Self]) -> Result<Self, ChannelError> {
        let id = optional_id(raw)?;
        let name = checked(&raw["name"], 128).ok_or_else(|| bad("a channel needs a name"))?;
        let models = list(raw, "models", 1000, 256, "models is a list of model ids")?;
        let mut f = json!({"name":name});
        if !raw["piProvider"].is_null() {
            let pi = s(raw, "piProvider");
            if pi.len() > 64
                || !pi.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !pi.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.')
                })
            {
                return Err(bad("piProvider is a pi provider id"));
            }
            f["piProvider"] = pi.into()
        }
        let gateway = match raw.get("transport") {
            None => false,
            Some(v) if v == "direct" => false,
            Some(v) if v == "gateway" => true,
            _ => return Err(bad("transport must be one of gateway, direct")),
        };
        if gateway {
            f["transport"] = "gateway".into()
        }
        if !raw["note"].is_null() {
            let note = raw["note"]
                .as_str()
                .filter(|n| n.encode_utf16().count() <= 500)
                .ok_or_else(|| bad("note must be a string up to 500 characters"))?
                .trim();
            if !note.is_empty() {
                f["note"] = note.into()
            }
        }
        if let Some(slots) = raw.get("modelSlots") {
            for (k, v) in slots
                .as_object()
                .ok_or_else(|| bad("modelSlots must be an object"))?
            {
                if !SLOTS.iter().any(|(slot, _)| slot == k) {
                    return Err(bad(
                        "modelSlots keys must be one of default, opus, sonnet, haiku, fast, subagent",
                    ));
                }
                if !v.is_null() && v != "" {
                    f["modelSlots"][k] = checked(v, 256)
                        .ok_or_else(|| bad(format!("modelSlots.{k} must be a non-empty model id")))?
                        .into()
                }
            }
        }
        let auth = authentication(raw)?;
        if auth != "auto" {
            f["authHeader"] = auth.into()
        }
        for name in ["headers", "extraEnv"] {
            let v = mapping(raw, name)?;
            if v != json!({}) {
                f[name] = v
            }
        }
        let mut fallback = list(
            raw,
            "fallbackIds",
            8,
            128,
            "fallbackIds must be an array of up to 8 channel ids",
        )?;
        fallback.retain(|v| Some(v.as_str()) != id);
        if !fallback.is_empty() {
            f["fallbackIds"] = fallback.into()
        }
        let key = checked_key(raw)?;
        f["endpoints"] = endpoints(&raw["endpoints"], gateway)?;
        if all.iter().any(|c| {
            Some(c.id()) != id && s(&c.fields, "name").to_lowercase() == name.to_lowercase()
        }) {
            return Err(bad("another channel has this name"));
        }
        let mut ch = if let Some(id) = id {
            let prev = find(all, id)?;
            f["id"] = id.into();
            if let Some(dsh) = prev.fields.get("dsh") {
                f["dsh"] = dsh.clone()
            }
            Self {
                fields: f,
                key: key.unwrap_or(&prev.key).into(),
                models,
                uses: prev.uses.clone(),
            }
        } else {
            let key = key.ok_or_else(|| bad("a new channel needs its key"))?;
            let slug = name
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("-")
                .to_ascii_lowercase();
            let base = if slug.is_empty() {
                "channel"
            } else {
                &slug[..slug.len().min(120)]
            };
            let mut id = base.to_owned();
            let mut i = 2;
            while all.iter().any(|c| c.id() == id) {
                id = format!("{base}-{i}");
                i += 1
            }
            f["id"] = id.into();
            Self {
                fields: f,
                key: key.into(),
                models,
                uses: BTreeSet::new(),
            }
        };
        ch.uses = ch.uses.iter().filter(|b| ch.fits(b)).cloned().collect();
        Ok(ch)
    }
}
fn find<'a>(rows: &'a [Channel], id: &str) -> Result<&'a Channel, ChannelError> {
    rows.iter()
        .find(|c| c.id() == id)
        .ok_or_else(|| err("unknown-channel", "no such channel on this host"))
}
fn route_name(b: &str, id: &str) -> String {
    if b == PI {
        format!("{PI}:{id}")
    } else {
        b.to_owned()
    }
}
fn route(b: &str, c: &Channel, rows: &[Channel]) -> Route {
    let mut channels = vec![c.clone()];
    if let Some(ids) = c.fields["fallbackIds"].as_array() {
        for id in ids {
            if let Some(fb) = rows
                .iter()
                .find(|row| row.id() == id && row.id() != c.id() && !row.key.is_empty())
            {
                channels.push(fb.clone())
            }
        }
    }
    // Backend membership is not part of the upstream configuration or its cooldown state.
    for channel in &mut channels {
        channel.uses.clear();
    }
    Route {
        backend: route_name(b, c.id()),
        channels,
    }
}
/// One instance per host data root. Mutations are serialized by the owner (Hub).
pub struct ChannelsV2 {
    root: PathBuf,
    vault: CredentialVault,
    rows: Vec<Channel>,
    targets: Vec<String>,
    detection: BTreeMap<String, Value>,
    live: BTreeMap<String, (usize, usize)>,
    pinned: BTreeMap<String, Route>,
    gateway: ChannelGateway,
}
impl ChannelsV2 {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, ChannelError> {
        let root = root.as_ref().to_path_buf();
        let vault = CredentialVault::new(&root.join("channel-vault"));
        let rows = match vault.load(REGISTRY)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(failed)?,
            None => vec![],
        };
        Ok(Self {
            root,
            vault,
            rows,
            targets: TARGETS.map(str::to_owned).into(),
            detection: BTreeMap::new(),
            live: BTreeMap::new(),
            pinned: BTreeMap::new(),
            gateway: ChannelGateway::new()?,
        })
    }
    pub fn set_targets(&mut self, targets: &[Value]) {
        self.detection = targets
            .iter()
            .map(|t| (s(t, "backend").to_owned(), t.clone()))
            .collect();
        self.targets = TARGETS
            .into_iter()
            .filter(|b| self.detection.contains_key(*b))
            .map(str::to_owned)
            .chain(
                self.detection
                    .keys()
                    .filter(|k| k.starts_with("acp:custom-"))
                    .cloned(),
            )
            .collect();
    }
    pub fn set_live(&mut self, backend: &str, total: usize, via_gateway: usize) {
        self.live.insert(backend.into(), (total, via_gateway));
        if via_gateway == 0 && self.pinned.remove(backend).is_some() {
            self.sync()
        }
    }
    fn sync(&self) {
        let mut routes: Vec<_> = self.pinned.values().cloned().collect();
        let mut hot = BTreeSet::new();
        for c in self.rows.iter().filter(|c| c.gateway()) {
            for b in &c.uses {
                if b != PI && self.live.get(b).is_some_and(|&(_, n)| n > 0) {
                    hot.insert(b.clone());
                }
                routes.push(route(b, c, &self.rows))
            }
        }
        self.gateway.sync(routes, &hot)
    }
    fn commit(
        &mut self,
        rows: Vec<Channel>,
        pinned: BTreeMap<String, Route>,
    ) -> Result<(), ChannelError> {
        if !pinned.is_empty() || rows.iter().any(|c| c.gateway() && !c.uses.is_empty()) {
            self.gateway.start()?
        }
        self.vault
            .store(REGISTRY, &serde_json::to_vec(&rows).map_err(failed)?)?;
        self.rows = rows;
        self.pinned = pinned;
        self.sync();
        Ok(())
    }
    pub(crate) fn activity_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        self.gateway.activity_counter()
    }
    pub fn gateway_status(&self) -> Value {
        self.gateway.status()
    }
    pub async fn shutdown(&mut self) {
        self.gateway.shutdown().await
    }
    fn active(&self, b: &str) -> impl Iterator<Item = &Channel> {
        self.rows.iter().filter(move |c| c.uses.contains(b))
    }
    pub(crate) fn launch_route(&self, backend: &str) -> Result<Vec<Channel>, ChannelError> {
        self.active(backend)
            .map(|c| {
                // Other backends' bindings do not affect this launch. A re-enabled
                // gateway may have the same ID but a different local endpoint token.
                let mut route = c.clone();
                route.uses.clear();
                if c.gateway() {
                    route.key = self.credentials(c, backend)?.1;
                }
                Ok(route)
            })
            .collect()
    }
    pub(crate) fn active_summary(&self, backend: &str) -> Value {
        let Some(c) = self.active(backend).next() else {
            return Value::Null;
        };
        let endpoints = &c.fields["endpoints"];
        let protocol = native(backend)
            .into_iter()
            .chain([A, C, R, G])
            .find(|p| endpoints[p.name()].is_string());
        let host = protocol
            .and_then(|p| reqwest::Url::parse(gw::base(p, s(endpoints, p.name()))).ok())
            .map(|url| url.authority().to_owned());
        json!({"id":c.id(),"name":c.fields["name"],"transport":if c.gateway(){"gateway"}else{"direct"},"protocol":protocol.map(Protocol::name),"host":host})
    }
    pub fn channels(&self) -> Reply {
        let targets: Vec<_> = self
            .targets
            .iter()
            .map(|b| {
                let mode = if b == PI { "many" } else { "one" };
                let mut v = json!({
                    "backend":b, "label":b, "installed":false, "mode":mode,
                    "account":"unknown", "oauth":"unknown",
                    "nativeProtocol":native(b).map_or("multi", Protocol::name),
                    "active":self.active(b).next().map(Channel::id),
                    "gatewayActive":self.active(b).any(Channel::gateway),
                    "liveCount":self.live.get(b).map_or(0, |t| t.0)
                });
                if let Some(row) = self.detection.get(b) {
                    for k in ["label", "installed", "account", "oauth", "oauthDetail"] {
                        if let Some(x) = row.get(k) {
                            v[k] = x.clone();
                        }
                    }
                }
                v
            })
            .collect();
        let channels: Vec<_> = self.rows.iter().map(|c| c.view(&self.targets)).collect();
        Ok(json!({"channels":channels,"targets":targets,"gateway":self.gateway_status()}))
    }
    pub fn save_channel(&mut self, params: Value) -> Reply {
        let mut rows = self.rows.clone();
        let ch = Channel::read(&params, &rows)?;
        let result = json!({"channel":ch.view(&self.targets)});
        let mut pinned = self.pinned.clone();
        if ch.gateway() {
            for b in &ch.uses {
                pinned.remove(b);
            }
        }
        if let Some(old) = rows.iter_mut().find(|row| row.id() == ch.id()) {
            *old = ch
        } else {
            rows.push(ch)
        }
        self.commit(rows, pinned)?;
        Ok(result)
    }
    pub fn use_channel(
        &mut self,
        channel_id: Option<&str>,
        backend: &str,
        on: Option<bool>,
        restart_live: bool,
    ) -> Reply {
        if !self.targets.iter().any(|b| b == backend) {
            return Err(bad(format!(
                "backend must be one of {}",
                self.targets.join(", ")
            )));
        }
        if channel_id.is_none() && on == Some(true) {
            return Err(bad("channelId is required when on is true"));
        }
        let enable = on.unwrap_or(true) && channel_id.is_some();
        let mut rows = self.rows.clone();
        if let Some(id) = channel_id {
            let ch = find(&rows, id)?;
            if enable && !ch.fits(backend) {
                return Err(err(
                    "channel-unfit",
                    format!("{backend} cannot use this channel"),
                ));
            }
            if enable && ch.key.is_empty() {
                return Err(err(
                    "missing-key",
                    "this channel has no saved API key on this host; save a key first",
                ));
            }
        }
        for c in &mut rows {
            if enable && Some(c.id()) == channel_id {
                c.uses.insert(backend.into());
            } else if channel_id.is_none() || Some(c.id()) == channel_id || enable && backend != PI
            {
                c.uses.remove(backend);
            }
        }
        let (live, via) = self.live.get(backend).copied().unwrap_or_default();
        let now_gateway = rows.iter().any(|c| c.uses.contains(backend) && c.gateway());
        let hot = live > 0 && backend != PI && now_gateway && live == via;
        let mut pinned = self.pinned.clone();
        if backend != PI {
            if now_gateway || restart_live || via == 0 {
                pinned.remove(backend);
            } else if let Some(previous) = self.active(backend).find(|c| c.gateway()) {
                pinned.insert(backend.into(), route(backend, previous, &self.rows));
            }
        }
        self.commit(rows, pinned)?;
        let mut result = self.channels()?;
        if let Some(id) = channel_id {
            result["channel"] = find(&self.rows, id)?.view(&self.targets)
        }
        result["hotSwitched"] = hot.into();
        result["restartRequired"] = (live > 0 && !hot).into();
        result["closedLive"] = 0.into();
        Ok(result)
    }
    /// Apply actual Hub CloseAll results, never count a requested close as a completed close.
    pub fn finish_restart(&mut self, backend: &str, result: &mut Value, closed: usize) {
        let (live, via) = self.live.get(backend).copied().unwrap_or_default();
        let left = live.saturating_sub(closed);
        self.set_live(backend, left, via.min(left));
        self.restart_result(backend, result, closed);
    }
    pub(crate) fn restart_result(&self, backend: &str, result: &mut Value, closed: usize) {
        let (left, _) = self.live.get(backend).copied().unwrap_or_default();
        result["closedLive"] = closed.into();
        result["restartRequired"] = (left > 0).into();
        if let Some(targets) = result["targets"].as_array_mut()
            && let Some(row) = targets.iter_mut().find(|t| t["backend"] == backend)
        {
            row["liveCount"] = left.into()
        }
        result["gateway"] = self.gateway_status()
    }
    pub fn remove_channel(&mut self, id: &str) -> Reply {
        find(&self.rows, id)?;
        let mut rows = self.rows.clone();
        rows.retain(|c| c.id() != id);
        for ch in &mut rows {
            if let Some(ids) = ch.fields["fallbackIds"].as_array_mut() {
                ids.retain(|v| v != id);
                if ids.is_empty() {
                    ch.fields
                        .as_object_mut()
                        .expect("channel fields")
                        .remove("fallbackIds");
                }
            }
        }
        let mut pinned = self.pinned.clone();
        pinned.retain(|_, r| r.channels[0].id() != id);
        for r in pinned.values_mut() {
            r.channels.retain(|c| c.id() != id)
        }
        self.commit(rows, pinned)?;
        Ok(json!({}))
    }
    pub async fn dispatch(&mut self, op: &str, params: Value) -> Reply {
        let required = || optional_id(&params)?.ok_or_else(|| bad("channelId is required"));
        match op {
            "channels" => self.channels(),
            "gateway-status" => Ok(self.gateway_status()),
            "channel-save" => self.save_channel(params),
            "channel-remove" => self.remove_channel(required()?),
            "channel-models" => self.channel_models(params).await,
            "channel-test" => self.test_channel(params).await,
            "channel-use" => {
                let id = if params.get("channelId") == Some(&Value::Null) {
                    None
                } else {
                    Some(required()?)
                };
                let on = params
                    .get("on")
                    .map(|v| v.as_bool().ok_or_else(|| bad("on must be true or false")))
                    .transpose()?;
                let restart = params
                    .get("restartLive")
                    .map(|v| {
                        v.as_bool()
                            .ok_or_else(|| bad("restartLive must be a boolean"))
                    })
                    .transpose()?
                    .unwrap_or(false);
                self.use_channel(id, s(&params, "backend"), on, restart)
            }
            "channel-dsh" => {
                let id = required()?;
                find(&self.rows, id)?;
                let mut rows = self.rows.clone();
                let c = rows
                    .iter_mut()
                    .find(|c| c.id() == id)
                    .expect("existing channel");
                if params.get("route") == Some(&Value::Null) {
                    c.fields
                        .as_object_mut()
                        .expect("channel fields")
                        .remove("dsh");
                } else {
                    c.fields["dsh"] = checked(&params["route"], 256)
                        .ok_or_else(|| bad("route must be a DSH route id or null"))?
                        .into()
                }
                let result = json!({"channel":c.view(&self.targets)});
                self.commit(rows, self.pinned.clone())?;
                Ok(result)
            }
            _ => Err(err("unknown-op", op)),
        }
    }
}

pub type Environment = BTreeMap<String, String>;
fn write_config(dir: &Path, name: &str, config: Value) -> Result<(), ChannelError> {
    std::fs::create_dir_all(dir)?;
    save(
        &dir.join(name),
        &serde_json::to_vec(&config).map_err(failed)?,
    )?;
    Ok(())
}
fn merge_env(env: &mut Environment, b: &str, c: &Channel) {
    if let Some(extra) = c.fields["extraEnv"].as_object() {
        for (k, v) in extra {
            let mut val = v.as_str().unwrap_or_default();
            if b == "codex" {
                let name = k.to_ascii_uppercase().replace('_', "");
                val = val.trim();
                if val.is_empty()
                    || ["APIKEY", "TOKEN", "SECRET", "PASSWORD", "AUTHORIZATION"]
                        .iter()
                        .any(|needle| name.contains(needle))
                {
                    continue;
                }
            }
            env.insert(k.into(), val.into());
        }
    }
}
fn pi_models(c: &Channel) -> Vec<String> {
    if c.models.is_empty() {
        c.primary().into_iter().map(str::to_owned).collect()
    } else {
        c.models.clone()
    }
}
impl ChannelsV2 {
    fn credentials(&self, c: &Channel, b: &str) -> Result<(String, String), ChannelError> {
        if !c.gateway() {
            return Ok((String::new(), c.key.clone()));
        }
        let endpoint = self
            .gateway
            .endpoint_for(&route_name(b, c.id()))
            .ok_or_else(|| {
                err(
                    "gateway-unavailable",
                    "local channel gateway is not available",
                )
            })?;
        Ok((endpoint.root_url, endpoint.token))
    }
    fn pi_env(&self) -> Result<Environment, ChannelError> {
        let dir = self.root.join("channel-home/pi");
        let mut env = Environment::new();
        let mut providers = json!({});
        for c in self.active(PI) {
            merge_env(&mut env, PI, c);
            let (root, key) = self.credentials(c, PI)?;
            if !c.gateway()
                && let Some(name) = c.fields["piProvider"].as_str()
            {
                let var = match name {
                    "google" => "GEMINI_API_KEY".into(),
                    "github-copilot" => "COPILOT_GITHUB_TOKEN".into(),
                    _ => format!(
                        "{}_API_KEY",
                        name.to_ascii_uppercase().replace(['-', '.'], "_")
                    ),
                };
                env.insert(var, key);
                continue;
            }
            let Some((p, url)) = [C, A, R, G]
                .into_iter()
                .find_map(|p| c.fields["endpoints"][p.name()].as_str().map(|url| (p, url)))
            else {
                continue;
            };
            let api = match p {
                A => "anthropic-messages",
                C => "openai-completions",
                R => "openai-responses",
                G => "google-generative-ai",
            };
            let base = if !c.gateway() {
                gw::base(p, url).into()
            } else {
                match p {
                    A => root,
                    G => format!("{root}/v1beta"),
                    _ => format!("{root}/v1"),
                }
            };
            let var = format!(
                "DSH_GO_PI_{}_API_KEY",
                c.id().to_ascii_uppercase().replace('-', "_")
            );
            env.insert(var.clone(), key);
            let id = format!("dsh-go-{}", c.id());
            providers[&id] = json!({"baseUrl":base,"api":api,"apiKey":var,"models":pi_models(c).iter().map(|m|json!({"id":m,"name":m})).collect::<Vec<_>>()});
            if !c.gateway() && c.fields["headers"].is_object() {
                providers[&id]["headers"] = c.fields["headers"].clone()
            }
        }
        if providers != json!({}) {
            write_config(&dir, "models.json", json!({"providers":providers}))?;
            env.insert(
                "PI_CODING_AGENT_DIR".into(),
                dir.to_string_lossy().into_owned(),
            );
        }
        Ok(env)
    }
    pub(crate) fn via_gateway(&self, backend: &str) -> bool {
        self.active(backend).any(Channel::gateway)
    }
    pub fn env_for_backend(&mut self, backend: &str) -> Result<Environment, ChannelError> {
        if self.via_gateway(backend) {
            self.gateway.start()?;
            self.sync()
        }
        let mut env = Environment::new();
        let Some(c) = self.active(backend).next() else {
            return Ok(env);
        };
        if backend == PI {
            return self.pi_env();
        }
        let (root, key) = self.credentials(c, backend)?;
        let gateway = c.gateway();
        let endpoints = &c.fields["endpoints"];
        let slots = &c.fields["modelSlots"];
        let model = c.primary();
        merge_env(&mut env, backend, c);
        let base = |p: Protocol| {
            if gateway {
                match p {
                    C | R => format!("{root}/v1"),
                    _ => root.clone(),
                }
            } else {
                gw::base(p, s(endpoints, p.name())).into()
            }
        };
        let custom = backend.starts_with("acp:custom-");
        let has = |p: Protocol| gateway || endpoints.get(p.name()).is_some();
        if backend == "claude" || custom && has(A) {
            env.insert("ANTHROPIC_BASE_URL".into(), base(A));
            if gateway
                || c.fields["authHeader"] == "x-api-key"
                || backend == "claude" && c.fields["authHeader"] != "bearer"
            {
                env.insert("ANTHROPIC_API_KEY".into(), key.clone());
            }
            if custom && gateway || !env.contains_key("ANTHROPIC_API_KEY") {
                env.insert("ANTHROPIC_AUTH_TOKEN".into(), key.clone());
            }
            for (slot, var) in SLOTS {
                if let Some(m) = slots[slot].as_str().or(model) {
                    env.insert(var.into(), m.into());
                }
            }
            if !gateway && let Some(h) = c.fields["headers"].as_object() {
                env.insert(
                    "ANTHROPIC_CUSTOM_HEADERS".into(),
                    h.iter()
                        .map(|(k, v)| format!("{k}: {}", v.as_str().unwrap_or_default()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
        if matches!(backend, "codex" | "acp:qwen") || custom && (has(C) || has(R)) {
            env.insert(
                "OPENAI_BASE_URL".into(),
                base(if backend == "codex" || !has(C) { R } else { C }),
            );
            env.insert("OPENAI_API_KEY".into(), key.clone());
            if let Some(m) = model {
                env.insert("OPENAI_MODEL".into(), m.into());
                if backend == "acp:qwen" {
                    env.insert("QWEN_MODEL".into(), m.into());
                }
            }
        }
        if matches!(backend, "acp:agy" | "acp:gemini") || custom && has(G) {
            env.insert("GEMINI_API_KEY".into(), key.clone());
            if gateway || !s(endpoints, "gemini").is_empty() {
                env.insert("GOOGLE_GEMINI_BASE_URL".into(), base(G));
            }
            if let Some(m) = model {
                env.insert("GEMINI_MODEL".into(), m.into());
            }
            if backend == "acp:gemini" {
                let dir = self.root.join("channel-home/gemini");
                write_config(
                    &dir.join(".gemini"),
                    "settings.json",
                    json!({"security":{"auth":{"selectedType":"gemini-api-key"}}}),
                )?;
                env.insert("GEMINI_CLI_HOME".into(), dir.to_string_lossy().into_owned());
            }
        }
        if backend == "acp:opencode" {
            let dir = self.root.join("channel-home/opencode");
            let p = [C, A, G, R]
                .into_iter()
                .find(|&p| has(p))
                .ok_or_else(|| bad("missing endpoint"))?;
            let mut url = base(p);
            let npm = match p {
                A => {
                    if !url.ends_with("/v1") {
                        url += "/v1"
                    }
                    "@ai-sdk/anthropic"
                }
                G => "@ai-sdk/google",
                _ => "@ai-sdk/openai-compatible",
            };
            let mut opts = json!({"baseURL":url,"apiKey":"{env:DSH_GO_OPENCODE_API_KEY}"});
            if !gateway && c.fields["headers"].is_object() {
                opts["headers"] = c.fields["headers"].clone()
            }
            let provider = format!("dsh-go-{}", c.id());
            let mut models = json!({});
            for m in pi_models(c) {
                models[&m] = json!({"name":m})
            }
            let mut cfg = json!({"$schema":"https://opencode.ai/config.json","provider":{(&provider):{"npm":npm,"name":c.fields["name"],"options":opts,"models":models}}});
            if let Some(m) = model {
                cfg["model"] = format!("{provider}/{m}").into()
            }
            write_config(&dir, "opencode.json", cfg)?;
            env.insert("DSH_GO_OPENCODE_API_KEY".into(), key);
            env.insert(
                "OPENCODE_CONFIG".into(),
                dir.join("opencode.json").to_string_lossy().into_owned(),
            );
        }
        Ok(env)
    }
}

struct Source {
    auth: String,
    headers: Value,
    key: String,
    client: reqwest::Client,
}
impl Source {
    fn modes(&self, p: Protocol) -> Vec<&str> {
        if p == A && self.auth == "auto" {
            vec!["x-api-key", "bearer"]
        } else {
            vec![&self.auth]
        }
    }
    fn request(
        &self,
        p: Protocol,
        url: &str,
        mode: &str,
        payload: Option<&Value>,
        listing: bool,
    ) -> Result<reqwest::RequestBuilder, ChannelError> {
        let mut h = gw::headers(p, &self.key, mode, &self.headers, false)?;
        if listing {
            let mut auth = gw::headers(p, &self.key, mode, &Value::Null, false)?;
            if mode == "bearer" && p == A {
                auth.remove("anthropic-version");
                h.remove("anthropic-version");
            }
            h.extend(auth)
        }
        let r = if let Some(b) = payload {
            self.client.post(url).json(b)
        } else {
            self.client.get(url)
        };
        Ok(r.headers(h).timeout(Duration::from_secs(15)))
    }
}
fn hint(status: u16, anthropic: bool, timedout: bool) -> Option<&'static str> {
    Some(match status {
        0 if timedout => "Request timed out. Verify baseUrl reachability and upstream latency.",
        0 => "Could not connect to upstream. Check baseUrl, DNS, TLS, and proxy settings.",
        300..=399 => {
            "Upstream returned a redirect (blocked to protect API key). Use the final endpoint URL."
        }
        401 | 403 if anthropic => {
            "Authentication failed. Check API key or switch authHeader between x-api-key and bearer."
        }
        401 | 403 => "Authentication failed. Verify the API key, permissions, and authHeader mode.",
        404 => {
            "Endpoint not found. Check whether baseUrl should include /v1 or specify a model for chat probe."
        }
        429 => "Rate limit or quota exceeded on this channel.",
        500.. => "Upstream server error. Try again later or configure a fallback channel.",
        _ => return None,
    })
}
fn probe_body(p: Protocol, model: &str) -> Value {
    match p {
        G => {
            json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":1}})
        }
        R => json!({"model":model,"input":"hi","max_output_tokens":16,"stream":false}),
        _ => {
            json!({"model":model,"messages":[{"role":"user","content":"hi"}],"max_tokens":1,"stream":false})
        }
    }
}
impl ChannelsV2 {
    fn source(
        &self,
        v: &Value,
        saved: Option<&Channel>,
        purpose: &str,
    ) -> Result<Source, ChannelError> {
        let key = checked_key(v)?
            .or_else(|| saved.map(|c| c.key.as_str()))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad(format!("{purpose} needs the key")))?;
        let stored = saved.map(|c| &c.fields).unwrap_or(&Value::Null);
        let auth = authentication(if v.get("authHeader").is_some() {
            v
        } else {
            stored
        })?;
        let headers = mapping(
            if v.get("headers").is_some() {
                v
            } else {
                stored
            },
            "headers",
        )?;
        Ok(Source {
            key: key.into(),
            auth: auth.into(),
            headers,
            client: self.gateway.client(),
        })
    }
    pub async fn channel_models(&self, params: Value) -> Reply {
        self.prepare_models(params)?.await
    }
    pub(crate) fn prepare_models(
        &self,
        params: Value,
    ) -> Result<impl Future<Output = Reply> + use<>, ChannelError> {
        let saved = optional_id(&params)?
            .map(|id| find(&self.rows, id))
            .transpose()?;
        let ep = match params.get("endpoints") {
            Some(v) if saved.is_none() || v != &json!({}) => endpoints(v, true)?,
            _ => saved
                .ok_or_else(|| bad("endpoints or channelId is required"))?
                .fields["endpoints"]
                .clone(),
        };
        let src = self.source(&params, saved, "listing models")?;
        Ok(async move {
            let mut failure = None;
            for p in [C, R, A, G] {
                let Some(base) = ep[p.name()].as_str() else {
                    continue;
                };
                let mut urls = vec![gw::models_url(p, base)];
                if p == G
                    && !base.is_empty()
                    && !base.ends_with("/v1")
                    && !base.ends_with("/v1beta")
                {
                    urls.push(format!("{base}/models?pageSize=1000"))
                }
                for url in urls {
                    let mut next = false;
                    for mode in src.modes(p) {
                        let request = src.request(p, &url, mode, None, true)?;
                        match request.send().await {
                            Ok(r) if !r.status().is_success() => {
                                let status = r.status().as_u16();
                                next |= matches!(status, 404 | 405);
                                failure.get_or_insert(format!("HTTP {status}"));
                                continue;
                            }
                            Ok(r) => {
                                if let Ok(v) = r.json::<Value>().await {
                                    let models = gw::model_ids(&v);
                                    if !models.is_empty() {
                                        return Ok(json!({"models":models}));
                                    }
                                }
                                failure.get_or_insert("no model list".into());
                            }
                            Err(e) => {
                                failure.get_or_insert(
                                    if e.is_timeout() {
                                        "timeout"
                                    } else {
                                        "unreachable"
                                    }
                                    .into(),
                                );
                            }
                        }
                        break;
                    }
                    if !next {
                        break;
                    }
                }
            }
            Err(err(
                "models-unavailable",
                failure.unwrap_or_else(|| "no address to ask".into()),
            ))
        })
    }
    pub async fn test_channel(&self, params: Value) -> Reply {
        self.prepare_test(params)?.await
    }
    pub(crate) fn prepare_test(
        &self,
        params: Value,
    ) -> Result<impl Future<Output = Reply> + use<>, ChannelError> {
        let saved = optional_id(&params)?
            .map(|id| find(&self.rows, id))
            .transpose()?;
        let probe = if params["probe"].is_null() {
            "auto"
        } else {
            s(&params, "probe")
        };
        if !matches!(probe, "auto" | "chat" | "models") {
            return Err(bad("probe must be auto, models or chat"));
        }
        let ep = saved
            .map(|c| &c.fields["endpoints"])
            .unwrap_or(&Value::Null);
        let p = if params.get("protocol").is_some() {
            Protocol::parse(s(&params, "protocol").trim())?
        } else {
            Protocol::ALL
                .into_iter()
                .find(|p| ep.get(p.name()).is_some())
                .ok_or_else(|| {
                    bad("protocol must be one of anthropic, openai, responses, gemini")
                })?
        };
        let base = if let Some(url) = params.get("baseUrl") {
            address(url, true, true)?
        } else {
            s(ep, p.name()).into()
        };
        let model = match params.get("model") {
            Some(m) => checked(m, 256),
            None => saved.and_then(Channel::primary),
        }
        .unwrap_or_default();
        let src = self.source(&params, saved, "testing a channel")?;
        let model = model.to_owned();
        let auto = probe == "auto";
        let mut chat = probe == "chat";
        Ok(async move {
            let model = model.as_str();
            let start = Instant::now();
            loop {
                let method = if chat { "chat" } else { "models" };
                let mut result = json!({"ok":false,"status":0,"latencyMs":0,"method":method,"protocol":p.name(),"modelCount":0,"models":[],"error":null,"hint":null});
                if chat && model.is_empty() {
                    result["error"] = "model is required for chat probe".into();
                    result["hint"] =
                        "Provide a model id to run a lightweight inference probe.".into();
                    return Ok(result);
                }
                let url = if chat {
                    gw::inference_url(p, &base, model, false)
                } else {
                    gw::models_url(p, &base)
                };
                let body = chat.then(|| probe_body(p, model));
                let mut status = 0;
                let mut timedout = false;
                for mode in src.modes(p) {
                    let request = src.request(p, &url, mode, body.as_ref(), false)?;
                    let response = async {
                        let r = request.send().await?;
                        Ok::<_, reqwest::Error>((r.status(), r.text().await?))
                    }
                    .await;
                    match response {
                        Err(e) => {
                            timedout = e.is_timeout();
                            status = 0;
                            result["error"] =
                                gw::redact(e.without_url().to_string(), &src.key).into();
                            break;
                        }
                        Ok((code, text)) => {
                            status = code.as_u16();
                            let text = gw::redact(text, &src.key);
                            let parsed = serde_json::from_str::<Value>(&text).ok();
                            if code.is_success() {
                                result["ok"] = true.into();
                                result["error"] = Value::Null;
                                if !chat && let Some(v) = parsed {
                                    let models = gw::model_ids(&v);
                                    result["modelCount"] = models.len().into();
                                    result["models"] = models.into()
                                }
                                break;
                            }
                            let msg = parsed
                                .as_ref()
                                .and_then(|v| {
                                    [&v["error"]["message"], &v["message"], &v["detail"]]
                                        .into_iter()
                                        .find_map(Value::as_str)
                                })
                                .unwrap_or(&text)
                                .trim();
                            let msg = if msg.is_empty() {
                                format!("HTTP {status}")
                            } else {
                                msg.chars().take(300).collect()
                            };
                            result["error"] = msg.into();
                            if !matches!(status, 401 | 403) {
                                break;
                            }
                        }
                    }
                }
                if !chat && auto && matches!(status, 404 | 405 | 501) && !model.is_empty() {
                    chat = true;
                    continue;
                }
                result["status"] = status.into();
                result["latencyMs"] = json!(start.elapsed().as_millis());
                result["hint"] = json!(hint(status, p == A && src.auth == "auto", timedout));
                return Ok(result);
            }
        })
    }
}
