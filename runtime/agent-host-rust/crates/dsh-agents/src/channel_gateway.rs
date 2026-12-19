//! Per-backend authenticated loopback routes. Only a running gateway owns a listener.
use crate::{
    ChannelError, bad,
    channels_v2::Channel,
    failed,
    gateway_translate::{self as wire, History, Protocol, StreamTranslator},
    s, uid,
};
use Protocol::{Anthropic as A, Gemini as G, OpenAi as C, Responses as R};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::watch, task::JoinHandle, time::timeout};

pub fn backend_slug_for(backend: &str) -> String {
    match backend {
        "claude" | "codex" => backend.into(),
        "acp:agy" | "acp:pi" | "acp:opencode" | "acp:gemini" | "acp:qwen" => backend[4..].into(),
        _ => format!(
            "c-{:.8}",
            format!("{:x}", Sha256::digest(backend.as_bytes()))
        ),
    }
}
pub(crate) fn base(p: Protocol, url: &str) -> &str {
    if !url.is_empty() {
        return url.trim_end_matches('/');
    }
    match p {
        A => "https://api.anthropic.com",
        C | R => "https://api.openai.com/v1",
        G => "https://generativelanguage.googleapis.com/v1beta",
    }
}
fn root(p: Protocol, url: &str) -> String {
    let url = base(p, url);
    match p {
        A => {
            let u = url
                .trim_end_matches("/messages/count_tokens")
                .trim_end_matches("/messages");
            if u.ends_with("/v1") {
                u.into()
            } else {
                format!("{u}/v1")
            }
        }
        G if !url.ends_with("/v1beta") && !url.ends_with("/v1") => format!("{url}/v1beta"),
        C | R => url
            .trim_end_matches("/chat/completions")
            .trim_end_matches("/responses")
            .into(),
        _ => url.into(),
    }
}
pub(crate) fn models_url(p: Protocol, url: &str) -> String {
    format!(
        "{}/models{}",
        root(p, url),
        match p {
            A => "?limit=1000",
            G => "?pageSize=1000",
            _ => "",
        }
    )
}
pub(crate) fn inference_url(p: Protocol, url: &str, model: &str, stream: bool) -> String {
    let u = root(p, url);
    match p {
        A => format!("{u}/messages"),
        C => format!("{u}/chat/completions"),
        R => format!("{u}/responses"),
        G => {
            let model = if model.is_empty() {
                "gemini-2.5-flash"
            } else {
                model
            };
            const COMPONENT: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
                .remove(b'.')
                .remove(b'-')
                .remove(b'_')
                .remove(b'~');
            let encoded = utf8_percent_encode(model, COMPONENT);
            let action = if stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            format!("{u}/models/{encoded}:{action}")
        }
    }
}
fn hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
            | "accept-encoding"
    )
}
pub(crate) fn headers(
    p: Protocol,
    key: &str,
    auth: &str,
    extra: &Value,
    translated: bool,
) -> Result<HeaderMap, ChannelError> {
    let mut h = HeaderMap::new();
    if p == A {
        h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    }
    let mode = match auth {
        "" | "auto" => match p {
            A => "x-api-key",
            G => "x-goog-api-key",
            _ => "bearer",
        },
        a => a,
    };
    let (name, value) = if mode == "bearer" {
        ("authorization", format!("Bearer {key}"))
    } else {
        (mode, key.into())
    };
    h.insert(
        HeaderName::from_bytes(name.as_bytes()).map_err(bad)?,
        HeaderValue::from_str(&value).map_err(bad)?,
    );
    if let Some(map) = extra.as_object() {
        for (k, v) in map {
            let k = HeaderName::from_bytes(k.as_bytes()).map_err(bad)?;
            if hop_by_hop(k.as_str())
                || translated
                    && p != A
                    && matches!(k.as_str(), "anthropic-beta" | "anthropic-version")
            {
                continue;
            }
            h.insert(
                k,
                HeaderValue::from_str(v.as_str().ok_or_else(|| bad("invalid header"))?)
                    .map_err(bad)?,
            );
        }
    }
    Ok(h)
}
pub(crate) fn model_ids(v: &Value) -> Vec<String> {
    [v, &v["data"], &v["models"]]
        .into_iter()
        .find_map(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| {
            r["supportedGenerationMethods"]
                .as_array()
                .is_none_or(|a| a.iter().any(|m| m == "generateContent"))
        })
        .filter_map(|r| {
            r.as_str()
                .or_else(|| r["id"].as_str())
                .or_else(|| r["name"].as_str())
        })
        .filter(|t| !t.trim().is_empty() && t.encode_utf16().count() <= 256)
        .map(|t| t.trim().trim_start_matches("models/").to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .take(1000)
        .collect()
}
fn models(p: Protocol, ids: &[String], owner: &str) -> Value {
    if p == G {
        json!({"models":ids.iter().map(|n|json!({"name":format!("models/{n}"),"supportedGenerationMethods":["generateContent"]})).collect::<Vec<_>>()})
    } else {
        json!({"object":"list","data":ids.iter().map(|n|json!({"id":n,"object":"model","created":0,"owned_by":owner})).collect::<Vec<_>>()})
    }
}
mod redactions;
use redactions::Redactions;
pub(crate) fn redact(text: String, key: &str) -> String {
    Redactions::new([key]).clean(text)
}
fn choose(p: Protocol, c: &Channel) -> Option<(Protocol, &str)> {
    match p {
        A => [A, C, R, G],
        C => [C, R, A, G],
        R => [R, C, A, G],
        G => [G, C, A, R],
    }
    .into_iter()
    .find_map(|p| c.fields["endpoints"][p.name()].as_str().map(|url| (p, url)))
}
fn target<'a>(c: &'a Channel, req: &'a str, changed: bool) -> &'a str {
    let slots = &c.fields["modelSlots"];
    let lower = req.to_ascii_lowercase();
    if let Some(v) = slots[req].as_str() {
        return v;
    }
    for slot in ["opus", "sonnet", "haiku", "fast", "subagent"] {
        if (lower.contains(slot) || slot == "fast" && lower.contains("fable"))
            && let Some(v) = slots[slot].as_str()
        {
            return v;
        }
    }
    if c.models().iter().any(|m| m == req) {
        return req;
    }
    if let Some(v) = slots["default"].as_str() {
        return v;
    }
    if (changed || req.is_empty())
        && let Some(m) = c.models().first()
    {
        return m;
    }
    req
}

#[derive(Clone)]
pub(crate) struct Route {
    pub backend: String,
    pub channels: Vec<Channel>,
}
#[derive(Default)]
struct Metrics {
    requests: u64,
    failovers: u64,
    cooldown: HashMap<String, (Instant, u32)>,
    last_error: Option<String>,
    latency: Option<u128>,
    protocol: Option<&'static str>,
    translated: bool,
    channel: usize,
    switched: bool,
    stale: BTreeSet<String>,
}
struct Active {
    route: Route,
    token: String,
    redactions: Redactions,
    history: History,
    metrics: Mutex<Metrics>,
}
impl Active {
    fn stats(&self) -> std::sync::MutexGuard<'_, Metrics> {
        self.metrics.lock().expect("route metrics")
    }
    fn view(&self) -> Option<Value> {
        let m = self.stats();
        if m.requests == 0 {
            return None;
        }
        let ch = &self.route.channels[m.channel];
        Some(json!({
            "backend":self.route.backend, "channelId":ch.id(), "channelName":ch.fields["name"],
            "requests":m.requests, "failovers":m.failovers, "lastError":m.last_error,
            "lastLatencyMs":m.latency, "translated":m.translated, "upstreamProtocol":m.protocol
        }))
    }
    fn candidates(&self) -> Vec<usize> {
        let mut m = self.stats();
        m.requests += 1;
        let now = Instant::now();
        let mut ready = Vec::new();
        let mut earliest = None;
        for (i, c) in self.route.channels.iter().enumerate() {
            if let Some(&(until, _)) = m.cooldown.get(c.id())
                && until > now
            {
                earliest = Some(earliest.map_or((until, i), |item| std::cmp::min(item, (until, i))))
            } else {
                ready.push(i)
            }
        }
        if ready.is_empty()
            && let Some((_, i)) = earliest
        {
            ready.push(i)
        }
        ready.truncate(3);
        ready
    }
    fn failed(&self, i: usize, status: u16, delay: Option<u64>, more: bool, msg: String) {
        let mut m = self.stats();
        m.last_error = Some(msg);
        if more {
            m.failovers += 1
        }
        let key = self.route.channels[i].id();
        let n = m.cooldown.get(key).map_or(0, |(_, n)| *n);
        let secs = match status {
            401 | 403 => 180,
            400 => 60 << n.min(3),
            _ => delay.unwrap_or(15 << n.min(5)),
        };
        m.cooldown.insert(
            key.into(),
            (Instant::now() + Duration::from_secs(secs.min(300)), n + 1),
        );
    }
}
#[derive(Clone)]
struct Shared {
    activities: Arc<std::sync::atomic::AtomicUsize>,
    client: Client,
    routes: Arc<Mutex<HashMap<String, Arc<Active>>>>,
}
pub struct Endpoint {
    pub root_url: String,
    pub token: String,
}
struct Server {
    port: u16,
    stop: watch::Sender<()>,
    task: JoinHandle<()>,
}
pub struct ChannelGateway {
    shared: Shared,
    server: Option<Server>,
}
impl ChannelGateway {
    pub fn new() -> Result<Self, ChannelError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(failed)?;
        Ok(Self {
            shared: Shared {
                client,
                activities: Default::default(),
                routes: Default::default(),
            },
            server: None,
        })
    }
    pub(crate) fn activity_counter(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.shared.activities.clone()
    }
    pub(crate) fn client(&self) -> Client {
        self.shared.client.clone()
    }
    pub fn start(&mut self) -> Result<(), ChannelError> {
        if self.server.is_some() {
            return Ok(());
        }
        let handle = tokio::runtime::Handle::try_current().map_err(failed)?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = TcpListener::from_std(listener)?;
        let (stop, mut rx) = watch::channel(());
        let app = Router::new()
            .fallback(handle_request)
            .with_state((self.shared.clone(), rx.clone()));
        let task = handle.spawn(async move {
            if let Err(e) = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.changed().await;
                })
                .await
            {
                eprintln!("channel gateway: {e}")
            }
        });
        self.server = Some(Server { port, stop, task });
        Ok(())
    }
    pub(crate) fn sync(&self, routes: Vec<Route>, hot: &BTreeSet<String>) {
        let mut active = self.shared.routes.lock().expect("routes");
        let mut next = HashMap::new();
        for route in routes {
            let slug = backend_slug_for(&route.backend);
            let prev = active.remove(&slug);
            let mut token = uid();
            let mut metrics = Metrics::default();
            let mut history = History::default();
            if let Some(old) = prev {
                if old.route.channels == route.channels {
                    next.insert(slug, old);
                    continue;
                }
                let m = old.stats();
                metrics.requests = m.requests;
                metrics.failovers = m.failovers;
                metrics.switched = m.requests > 0;
                let same = old.route.channels[0].id() == route.channels[0].id();
                if same || hot.contains(&route.backend) {
                    token = old.token.clone();
                    history = old.history.clone()
                }
            }
            next.insert(
                slug,
                Arc::new(Active {
                    redactions: Redactions::new(
                        route
                            .channels
                            .iter()
                            .map(|c| c.key.as_str())
                            .chain([token.as_str()]),
                    ),
                    route,
                    token,
                    history,
                    metrics: Mutex::new(metrics),
                }),
            );
        }
        *active = next;
    }
    pub fn endpoint_for(&self, backend: &str) -> Option<Endpoint> {
        let port = self.server.as_ref()?.port;
        let slug = backend_slug_for(backend);
        let token = self
            .shared
            .routes
            .lock()
            .expect("routes")
            .get(&slug)?
            .token
            .clone();
        Some(Endpoint {
            root_url: format!("http://127.0.0.1:{port}/gw/{slug}"),
            token,
        })
    }
    pub fn status(&self) -> Value {
        // Do not nest the routing lock with metrics locks or JSON construction.
        let active: Vec<_> = self
            .shared
            .routes
            .lock()
            .expect("routes")
            .values()
            .cloned()
            .collect();
        let mut routes: Vec<_> = active.into_iter().filter_map(|r| r.view()).collect();
        routes.sort_by(|a, b| s(a, "backend").cmp(s(b, "backend")));
        let mut status = json!({"running":self.server.is_some(),"host":"127.0.0.1","port":self.server.as_ref().map_or(0,|s|s.port)});
        status["routes"] = Value::Array(routes);
        status
    }
    pub async fn shutdown(&mut self) {
        if let Some(server) = self.server.take() {
            let _ = server.stop.send(());
            let _ = server.task.await;
        }
        self.shared.routes.lock().expect("routes").clear()
    }
}
impl Drop for ChannelGateway {
    fn drop(&mut self) {
        self.shared.routes.lock().expect("routes").clear();
        if let Some(server) = self.server.take() {
            let _ = server.stop.send(());
            server.task.abort()
        }
    }
}
#[derive(PartialEq)]
enum Kind {
    Infer,
    Models,
    Count,
}
struct Incoming {
    activity: Arc<crate::hub::Activity>,
    p: Protocol,
    kind: Kind,
    model: String,
    stream: bool,
    body: Value,
    headers: HeaderMap,
    shutdown: watch::Receiver<()>,
}
fn error(p: Protocol, status: StatusCode, code: &str, msg: &str) -> Response {
    (status, Json(p.error(status.as_u16(), code, msg))).into_response()
}
fn token(req: &Request) -> String {
    let h = req.headers();
    if let Some(t) = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|t| t.split_once(' '))
        && t.0.eq_ignore_ascii_case("bearer")
    {
        return t.1.trim().into();
    }
    for k in ["x-api-key", "x-goog-api-key"] {
        if let Some(t) = h.get(k).and_then(|v| v.to_str().ok()) {
            return t.trim().into();
        }
    }
    reqwest::Url::parse(&format!(
        "http://localhost/?{}",
        req.uri().query().unwrap_or_default()
    ))
    .ok()
    .and_then(|url| {
        url.query_pairs()
            .find(|(k, _)| k == "key")
            .map(|(_, v)| v.into_owned())
    })
    .unwrap_or_default()
}
async fn handle_request(
    State((shared, mut shutdown)): State<(Shared, watch::Receiver<()>)>,
    req: Request,
) -> Response {
    let request = route_request(&shared, req, shutdown.clone());
    tokio::select! {
        _ = shutdown.changed() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        reply = request => reply,
    }
}
async fn route_request(shared: &Shared, req: Request, shutdown: watch::Receiver<()>) -> Response {
    let missing = || {
        error(
            C,
            StatusCode::NOT_FOUND,
            "not_found",
            "unsupported gateway endpoint",
        )
    };
    let Some((slug, path)) = req
        .uri()
        .path()
        .strip_prefix("/gw/")
        .and_then(|t| t.split_once('/'))
    else {
        return missing();
    };
    let route = shared.routes.lock().expect("routes").get(slug).cloned();
    let Some(active) = route else {
        return missing();
    };
    if !bool::from(active.token.as_bytes().ct_eq(token(&req).as_bytes())) {
        return error(
            C,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid gateway token",
        );
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_prefix("v1/").unwrap_or(path);
    let mut kind = Kind::Infer;
    let mut model = String::new();
    let mut stream = false;
    let p = match (req.method(), path) {
        (&Method::GET, "models" | "v1beta/models") => {
            kind = Kind::Models;
            if path == "models" { C } else { G }
        }
        (&Method::POST, "messages/count_tokens") => {
            kind = Kind::Count;
            A
        }
        (&Method::POST, "messages") => A,
        (&Method::POST, "responses") => R,
        (&Method::POST, "chat/completions") => C,
        (&Method::POST, path) => {
            let Some((m, action)) = path
                .strip_prefix("v1beta/")
                .unwrap_or(path)
                .strip_prefix("models/")
                .and_then(|s| s.rsplit_once(':'))
            else {
                return missing();
            };
            stream = match action {
                "streamGenerateContent" => true,
                "generateContent" => false,
                _ => return missing(),
            };
            if m.is_empty()
                || m.split('%').skip(1).any(|s| {
                    s.get(..2)
                        .is_none_or(|h| !h.bytes().all(|b| b.is_ascii_hexdigit()))
                })
            {
                return error(
                    G,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "malformed model path",
                );
            }
            let Ok(v) = percent_decode_str(m).decode_utf8() else {
                return error(
                    G,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "invalid model",
                );
            };
            model = v.trim_start_matches("models/").into();
            G
        }
        _ => return missing(),
    };
    let activity = Arc::new(crate::hub::Activity::start(&shared.activities));
    let (parts, body) = req.into_parts();
    let body = if kind == Kind::Models {
        Value::Null
    } else {
        let Ok(bytes) = to_bytes(body, 32 * 1024 * 1024).await else {
            return error(
                p,
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "request exceeds 32 MiB",
            );
        };
        let Ok(v @ Value::Object(_)) = serde_json::from_slice(&bytes) else {
            return error(
                p,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "invalid JSON request body",
            );
        };
        if p != G {
            model = s(&v, "model").trim().into();
            stream = v["stream"] == true
        }
        v
    };
    let incoming = Incoming {
        activity,
        p,
        kind,
        model,
        stream,
        body,
        headers: parts.headers,
        shutdown,
    };
    match forward(&shared.client, &active, incoming).await {
        Ok(r) => r,
        Err(e) => error(p, StatusCode::BAD_REQUEST, &e.code, &e.message),
    }
}
fn retryable(status: u16, msg: &str) -> bool {
    if status != 400 {
        return matches!(status, 401 | 403 | 408 | 429 | 500 | 502 | 503 | 504 | 529);
    }
    let lower = msg.to_lowercase().replace(['-', '_'], " ");
    if lower.contains("invalid request error") && lower.contains("schema") {
        return false;
    }
    if [
        "context length",
        "prompt is too long",
        "too many tokens",
        "json schema",
        "content policy",
        "safety",
        "blocked",
        "previous response not found",
    ]
    .iter()
    .any(|word| lower.contains(word))
    {
        return false;
    }
    [
        "insufficient quota",
        "quota exceeded",
        "exceeded your current quota",
        "insufficient balance",
        "balance is not enough",
        "out of credits",
        "credit balance",
        "billing",
        "rate limit",
        "concurrency limit",
        "too many concurrent",
        "model not found",
        "余额不足",
        "额度耗尽",
        "额度不足",
        "并发超限",
        "模型已下线",
    ]
    .iter()
    .any(|word| lower.contains(word))
        || lower.contains("model")
            && [
                "deprecated",
                "decommissioned",
                "not available",
                "does not exist",
            ]
            .iter()
            .any(|word| lower.contains(word))
}
struct Failure {
    status: StatusCode,
    msg: String,
    code: String,
    delay: Option<u64>,
    raw: Option<Box<Value>>,
}
impl Failure {
    fn new(code: &str, msg: impl ToString) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            msg: msg.to_string(),
            code: code.into(),
            delay: None,
            raw: None,
        }
    }
}
impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        Self::new("upstream_unreachable", e.without_url())
    }
}
struct Attempt<'a> {
    client: &'a Client,
    active: &'a Arc<Active>,
    incoming: &'a Incoming,
    channel: &'a Channel,
    up: Protocol,
    model: &'a str,
    base: &'a str,
    headers: HeaderMap,
    more: bool,
}
impl Attempt<'_> {
    async fn send(&self, mut body: Value, expanded: Value) -> Result<Response, Failure> {
        let q = self.incoming;
        let translated = q.p != self.up;
        let url = match q.kind {
            Kind::Models => models_url(self.up, self.base),
            Kind::Count => format!("{}/messages/count_tokens", root(A, self.base)),
            Kind::Infer => inference_url(self.up, self.base, self.model, q.stream),
        };
        let mut downgraded = false;
        let res = loop {
            let builder = if q.kind == Kind::Models {
                self.client.get(&url)
            } else {
                self.client.post(&url).json(&body)
            };
            let r = builder.headers(self.headers.clone()).send().await?;
            let status = r.status();
            if status.is_success() {
                break r;
            }
            let delay = r
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()?.parse().ok());
            let text = r.text().await?;
            if status == 400
                && translated
                && self.up == C
                && !downgraded
                && let Some(fields) = body.as_object_mut()
            {
                let lower = text.to_lowercase();
                downgraded = true;
                if (lower.contains("stream_options") || lower.contains("include_usage"))
                    && fields.remove("stream_options").is_some()
                {
                    continue;
                }
                if lower.contains("max_completion_tokens")
                    && let Some(max) = fields.remove("max_completion_tokens")
                {
                    fields.insert("max_tokens".into(), max);
                    continue;
                }
            }
            let raw = serde_json::from_str::<Value>(&text).ok();
            let e = raw
                .as_ref()
                .map(|v| v.get("error").unwrap_or(v))
                .unwrap_or(&Value::Null);
            let code = ["type", "code", "status"]
                .iter()
                .find_map(|k| e[*k].as_str())
                .unwrap_or("upstream_error")
                .into();
            let msg = e["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| self.active.redactions.clean(text));
            return Err(Failure {
                status,
                msg,
                code,
                delay,
                raw: raw.map(Box::new),
            });
        };
        let model = if q.model.is_empty() {
            self.model
        } else {
            &q.model
        };
        let passthrough = !translated && q.kind == Kind::Infer;
        let status = res.status();
        let mut headers = HeaderMap::new();
        if passthrough {
            for (name, value) in res.headers() {
                if !hop_by_hop(name.as_str())
                    && !matches!(name.as_str(), "content-encoding" | "set-cookie")
                {
                    headers.append(name, value.clone());
                }
            }
        }
        if q.kind == Kind::Infer && q.stream {
            let mut reply = self.stream(res, model, expanded).await?;
            if passthrough {
                *reply.status_mut() = status;
                reply.headers_mut().extend(headers);
            }
            return Ok(reply);
        }
        let text = self.active.redactions.clean(res.text().await?);
        if passthrough {
            headers
                .entry("content-type")
                .or_insert(HeaderValue::from_static("application/json; charset=utf-8"));
            return Ok((status, headers, Body::from(text)).into_response());
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| {
            Failure::new(
                "invalid_upstream_json",
                "upstream returned non-JSON response",
            )
        })?;
        let reply = if !translated || q.kind == Kind::Count {
            v
        } else if q.kind == Kind::Models {
            models(q.p, &model_ids(&v), s(&self.channel.fields, "name"))
        } else {
            let reply = wire::response_with_history(self.up, q.p, &v, model, &self.active.history);
            if q.p == R && reply["output"].is_array() {
                self.active.history.remember(&expanded, &reply)
            }
            reply
        };
        Ok(Json(reply).into_response())
    }
    async fn stream(
        &self,
        mut res: reqwest::Response,
        model: &str,
        expanded: Value,
    ) -> Result<Response, Failure> {
        let active = self.active.clone();
        let mut translator = StreamTranslator::new(self.up, self.incoming.p, model)
            .with_history(active.history.clone());
        let first = loop {
            let Some(chunk) = res.chunk().await? else {
                let tail = translator
                    .finish()
                    .map_err(|e| Failure::new(&e.code, &e.message))?;
                if tail.is_empty() {
                    return Err(Failure::new(
                        "empty_stream",
                        "upstream closed stream before first byte",
                    ));
                }
                break tail;
            };
            let output = translator
                .push(&chunk)
                .map_err(|e| Failure::new(&e.code, &e.message))?;
            if !output.is_empty() {
                break output;
            }
            if translator.is_done() {
                return Err(Failure::new(
                    "empty_stream",
                    "upstream ended before first event",
                ));
            }
        };
        if self.more
            && let Some(e) = &translator.error
            && [
                "rate_limit",
                "rate limit",
                "quota",
                "overloaded",
                "insufficient_balance",
                "temporarily unavailable",
                "server_error",
                "internal error",
                "503",
                "529",
                "429",
            ]
            .iter()
            .any(|word| e.to_lowercase().contains(word))
        {
            return Err(Failure::new("upstream_error", e));
        }
        let mut shutdown = self.incoming.shutdown.clone();
        let activity = self.incoming.activity.clone();
        let stream = async_stream::stream! {
            let _activity = activity;
            let mut output = first;
            loop {
                if let Some(reply) = translator.completed.take() {
                    active.history.remember(&expanded, &reply);
                }
                if let Some(msg) = &translator.error {
                    active.stats().last_error = Some(active.redactions.text(msg.clone()));
                }
                if !output.is_empty() {
                    yield Ok::<_,std::io::Error>(active.redactions.sse(output));
                }
                if translator.is_done() { break; }
                let chunk = tokio::select! {
                    _ = shutdown.changed() => break,
                    chunk = res.chunk() => chunk,
                };
                output = match chunk {
                    Ok(Some(bytes)) => translator.push(&bytes),
                    Ok(None) => translator.finish(),
                    Err(e) => Err(failed(e.without_url())),
                }.unwrap_or_else(|e| translator.fail(&e.code, &e.message));
            }
        };
        Ok((
            [
                ("content-type", "text/event-stream; charset=utf-8"),
                ("cache-control", "no-cache"),
            ],
            Body::from_stream(stream),
        )
            .into_response())
    }
}
async fn forward(
    client: &Client,
    active: &Arc<Active>,
    q: Incoming,
) -> Result<Response, ChannelError> {
    let candidates = active.candidates();
    let mut last = None;
    let estimate = || {
        Json(json!({"input_tokens":wire::estimate_anthropic_input_tokens(&q.body)})).into_response()
    };
    for (pos, &i) in candidates.iter().enumerate() {
        let ch = &active.route.channels[i];
        let Some((up, base)) = choose(q.p, ch) else {
            continue;
        };
        let translated = q.p != up;
        let more = pos + 1 < candidates.len();
        let changed = {
            let mut m = active.stats();
            m.channel = i;
            m.protocol = Some(up.name());
            m.translated = translated;
            m.switched || m.stale.contains(&q.model)
        };
        if q.kind == Kind::Count && translated {
            return Ok(estimate());
        }
        let model = target(ch, &q.model, translated || i != 0 || changed);
        let mut h = headers(
            up,
            &ch.key,
            s(&ch.fields, "authHeader"),
            &ch.fields["headers"],
            translated,
        )?;
        if !translated && up == A {
            for k in ["anthropic-beta", "anthropic-version"] {
                if let Some(v) = q.headers.get(k)
                    && !ch.fields["headers"]
                        .as_object()
                        .is_some_and(|m| m.keys().any(|name| name.eq_ignore_ascii_case(k)))
                {
                    h.insert(k, v.clone());
                }
            }
        }
        let expanded = if translated && q.p == R {
            active.history.expand(&q.body)?
        } else {
            Value::Null
        };
        let body = if q.kind == Kind::Models {
            Value::Null
        } else {
            wire::encode_request(
                q.p,
                up,
                if expanded.is_null() {
                    &q.body
                } else {
                    &expanded
                },
                model,
                q.stream,
                &active.history,
            )?
        };
        let start = Instant::now();
        let attempt = Attempt {
            client,
            active,
            incoming: &q,
            channel: ch,
            up,
            model,
            base,
            headers: h,
            more,
        };
        let result = timeout(Duration::from_secs(25), attempt.send(body, expanded))
            .await
            .unwrap_or_else(|_| {
                Err(Failure {
                    status: StatusCode::GATEWAY_TIMEOUT,
                    ..Failure::new("timeout", "upstream TTFB timeout after 25000ms")
                })
            });
        match result {
            Ok(response) => {
                let mut m = active.stats();
                m.cooldown.remove(ch.id());
                m.last_error = None;
                m.latency = Some(start.elapsed().as_millis());
                if i == 0 && q.kind == Kind::Infer {
                    if m.switched && model != q.model {
                        m.stale.insert(q.model.clone());
                    }
                    m.switched = false
                }
                return Ok(response);
            }
            Err(e) => {
                let status = e.status.as_u16();
                let msg = active.redactions.text(e.msg);
                let retry = if status == 400
                    && let Some(raw) = &e.raw
                {
                    retryable(status, &raw.to_string())
                } else {
                    retryable(status, &msg)
                };
                if retry {
                    active.failed(i, status, e.delay, more, format!("HTTP {status}"));
                    if more {
                        continue;
                    }
                } else {
                    active.stats().last_error = Some(format!("HTTP {status}"))
                }
                if q.kind == Kind::Count && matches!(status, 404 | 405 | 501) {
                    return Ok(estimate());
                }
                last = Some(if !translated && let Some(mut v) = e.raw {
                    active.redactions.scrub(&mut v);
                    (e.status, Json(v)).into_response()
                } else {
                    error(q.p, e.status, &active.redactions.text(e.code), &msg)
                });
                break;
            }
        }
    }
    if q.kind == Kind::Models {
        let ch = &active.route.channels[0];
        return Ok(Json(models(q.p, ch.models(), s(&ch.fields, "name"))).into_response());
    }
    Ok(last.unwrap_or_else(|| {
        error(
            q.p,
            StatusCode::BAD_GATEWAY,
            "no_upstream",
            "no compatible upstream endpoint",
        )
    }))
}

#[cfg(test)]
mod redaction_tests {
    use super::*;
    #[test]
    fn json_masks_decoded_strings_not_literals() {
        let patterns = Redactions::new([
            "demo-key",
            "demo/path",
            "abc",
            "true",
            "false",
            "null",
            "17",
        ]);
        let body = r#"{"ok":true,"demo\u002dkey":["demo\/path", "abc", "true false null 17",false,null,17]}"#;
        assert_eq!(
            serde_json::from_str::<Value>(&patterns.clean(body.into())).unwrap(),
            json!({"ok":true,"[REDACTED]":["[REDACTED]","[REDACTED]","[REDACTED] [REDACTED] [REDACTED] [REDACTED]",false,null,17]})
        );
        assert_eq!(redact("abc".into(), "abc"), "[REDACTED]");
        for (key, value) in [
            ("demo-key", r#""demo\u002dkey""#),
            ("demo/path", r#""demo\/path""#),
        ] {
            assert_eq!(redact(value.into(), key), r#""[REDACTED]""#);
        }
    }
    #[test]
    fn passthrough_waits_for_complete_sse_events() {
        let mut t = StreamTranslator::new(C, C, "model");
        let partial = b"id: 1\r\ndata: {\"ok\":true,\r\ndata: \"text\":\"demo\\u00";
        assert!(t.push(partial).unwrap().is_empty());
        let events = t
            .push(b"2dkey\"}\r\n\r\ndata: \"demo\\/path\"\n\ndata: [DONE]\n\n")
            .unwrap();
        let patterns = Redactions::new(["demo-key", "demo/path", "true"]);
        let clean = patterns.sse(events);
        assert!(clean.starts_with("id: 1\r\n"));
        let frames = wire::SseParser::default().push(clean.as_bytes()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&frames[0].1).unwrap(),
            json!({"ok":true,"text":"[REDACTED]"})
        );
        assert_eq!(frames[1].1, r#""[REDACTED]""#);
        assert_eq!(frames[2].1, "[DONE]");
    }
    #[test]
    fn sse_bom_and_line_endings_are_scrubbed_per_complete_event() {
        let patterns = Redactions::new(["demo-key", "demo/path"]);
        for (prefix, eol) in [("\u{feff}", "\n"), ("", "\r"), ("\u{feff}", "\r\n")] {
            let input = format!(
                r#"{prefix}data: {{"a":"demo\u002dkey",{eol}data: "b":"demo\/path"}}{eol}{eol}data: [DONE]{eol}{eol}"#
            );
            let mut t = StreamTranslator::new(C, C, "model");
            let mut parser = wire::SseParser::default();
            let mut clean = String::new();
            let mut frames = vec![];
            for b in input.bytes() {
                frames.extend(parser.push(&[b]).unwrap());
                clean += &patterns.sse(t.push(&[b]).unwrap());
            }
            assert!(t.finish().unwrap().is_empty());
            assert!(clean.starts_with("data: "));
            if eol == "\r\n" {
                assert!(clean.ends_with("\r\n\r\ndata: [DONE]\r\n\r\n"));
            }
            assert_eq!(frames.len(), 2);
            assert_eq!(
                serde_json::from_str::<Value>(&frames[0].1).unwrap(),
                json!({"a":"demo-key","b":"demo/path"})
            );
            let output = wire::SseParser::default().push(clean.as_bytes()).unwrap();
            assert_eq!(output.len(), 2);
            assert_eq!(
                serde_json::from_str::<Value>(&output[0].1).unwrap(),
                json!({"a":"[REDACTED]","b":"[REDACTED]"})
            );
            assert_eq!(output[1].1, "[DONE]");
        }
    }
    #[test]
    fn escaped_secret_is_not_partially_replaced_by_its_raw_form() {
        for key in ["fixture\\", "\"fixture", "fixture\"\\end"] {
            let body = json!({"message":key}).to_string();
            assert_eq!(redact(body, key), r#"{"message":"[REDACTED]"}"#);
        }
    }
    #[test]
    fn route_patterns_cover_raw_and_json_and_reuse_unmatched_input() {
        let special = "fixt\"ure\\a\n";
        let patterns = Redactions::new(["plain-key", special, "plain-key", "abc", "fixture-token"]);
        let body = String::from(r#"{ "ok" : true }"#);
        let ptr = body.as_ptr();
        let clean = patterns.clean(body);
        assert_eq!(clean.as_ptr(), ptr);
        let clear = String::from("data: ordinary 汉字 xyz\n\n");
        let ptr = clear.as_ptr();
        let clean = patterns.sse(clear);
        assert_eq!(clean.as_ptr(), ptr);
        assert_eq!(clean, "data: ordinary 汉字 xyz\n\n");
        let input = format!(
            "plain-key {special} {} fixture-token plain-key",
            json!(special)
        );
        assert_eq!(
            patterns.clean(input),
            "[REDACTED] [REDACTED] \"[REDACTED]\" [REDACTED] [REDACTED]"
        );
    }
}
