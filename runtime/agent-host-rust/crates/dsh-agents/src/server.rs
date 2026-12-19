use crate::session::{Attachment, Session};
use crate::{ChannelError, Hub, Reply, bad, commands::MAX, err, files::save, now, s, uid};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{
        Query, Request, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{any, get, post},
};
use dsh_types::{GatewayDeviceId, HostJsonV1, UiSessionSnapshot};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible, io, path::Path, sync::Arc};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{mpsc, watch},
    task::JoinSet,
};
const ROOT: &str = "/dsh-go/v1/agent-backends";
#[derive(Clone, Copy)]
pub struct PeerContext {
    pub device: GatewayDeviceId,
}
impl PeerContext {
    pub fn from_transport(transport: &impl dsh_protocol::noise::Transport) -> Self {
        Self {
            device: GatewayDeviceId::from_public_key(transport.remote_public_key()),
        }
    }
}
#[async_trait::async_trait]
pub trait Gateway: Send + Sync {
    fn states(&self) -> watch::Receiver<Value>;
    async fn command(&self, request: Value) -> Reply;
}
pub trait HostControl: Send + Sync {
    fn status(&self, ping: bool) -> io::Result<Value>;
    fn autostart(&self, on: bool) -> io::Result<()>;
    fn register_ui(&self, executable: &Path) -> io::Result<()>;
}
#[derive(Default)]
struct TrayState {
    exiting_pid: Option<u32>,
    menu: HashMap<String, String>,
    pending: Option<&'static str>,
}
#[derive(Clone)]
pub struct HostHttpService {
    pub hub: Hub,
    token: Arc<str>,
    started: u64,
    snapshot: watch::Sender<Arc<UiSessionSnapshot>>,
    persisted: watch::Receiver<(Arc<UiSessionSnapshot>, Option<String>)>,
    stop: watch::Sender<bool>,
    control: Option<Arc<dyn HostControl>>,
    tray_owned: bool,
    tray: Arc<std::sync::Mutex<TrayState>>,
    restart: watch::Sender<bool>,
    web_stop: watch::Sender<()>,
    web: Arc<tokio::sync::Mutex<crate::web::Dsh>>,
    gateway: Option<Arc<dyn Gateway>>,
}
impl HostHttpService {
    pub fn new(hub: Hub, token: String) -> io::Result<Self> {
        if token.is_empty() {
            return Err(io::Error::other("empty host token"));
        }
        let path = hub.root.join("ui-snapshot.json");
        let initial = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            UiSessionSnapshot::default()
        };
        let (snapshot, mut rx) = watch::channel(Arc::new(initial));
        let (ack, persisted) = watch::channel((snapshot.borrow().clone(), None));
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let value = rx.borrow_and_update().clone();
                let file = path.clone();
                let pending = value.clone();
                let result = tokio::task::spawn_blocking(move || {
                    save(&file, &serde_json::to_vec(&*pending)?)
                })
                .await
                .map_err(io::Error::other)
                .and_then(|v| v);
                let failure = result.err().map(|e| e.to_string());
                if let Some(error) = &failure {
                    eprintln!("UI snapshot: {error}")
                }
                ack.send_replace((value, failure));
            }
        });
        Ok(Self {
            web_stop: watch::channel(()).0,
            web: Arc::new(tokio::sync::Mutex::new(crate::web::Dsh::new(&hub.root)?)),
            control: None,
            tray_owned: false,
            tray: Default::default(),
            restart: watch::channel(false).0,
            hub,
            token: token.into(),
            started: now(),
            snapshot,
            persisted,
            stop: watch::channel(false).0,
            gateway: None,
        })
    }
    pub fn exiting_ui_pid(&self) -> Option<u32> {
        self.tray.lock().expect("tray lock poisoned").exiting_pid
    }
    pub fn can_wake_ui(&self, pid: u32) -> bool {
        self.exiting_ui_pid() != Some(pid)
    }
    pub fn tray_menu(&self) -> HashMap<String, String> {
        self.tray.lock().expect("tray lock poisoned").menu.clone()
    }
    pub fn queue_tray_action(&self, action: &'static str) {
        self.tray.lock().expect("tray lock poisoned").pending = Some(action);
    }
    fn take_tray_action(&self) -> Option<&'static str> {
        self.tray.lock().expect("tray lock poisoned").pending.take()
    }
    fn update_menu(&self, menu: &Value) -> Result<(), ChannelError> {
        let labels: HashMap<String, String> = serde_json::from_value(menu.clone()).map_err(bad)?;
        let mut tray = self.tray.lock().map_err(crate::failed)?;
        for key in [
            "open",
            "pair",
            "checkUpdate",
            "renderMode",
            "autostart",
            "quit",
        ] {
            if let Some(label) = labels.get(key) {
                tray.menu.insert(key.into(), label.clone());
            }
        }
        Ok(())
    }
    pub fn with_tray(mut self, owned: bool) -> Self {
        self.tray_owned = owned;
        self
    }
    pub fn with_control(mut self, control: Arc<dyn HostControl>) -> Self {
        self.control = Some(control);
        self
    }
    pub fn restarting(&self) -> bool {
        *self.restart.borrow()
    }
    pub async fn finish_web(&self) -> io::Result<Option<dsh_os::ManagedChild>> {
        let mut web = self.web.lock().await;
        if self.restarting() {
            return Ok(web.child.take());
        }
        web.stop()?;
        Ok(None)
    }
    pub async fn dsh_port(&self) -> Result<u16, ChannelError> {
        let _activity = self.hub.activity()?;
        let mut interrupt = self.web_stop.subscribe();
        let mut stop = self.stop.subscribe();
        tokio::select! {
            _ = stop.wait_for(|s| *s) => Err(err("disposed", "host is closing")),
            _=interrupt.changed()=>Err(err("stopped","DSH Web stopped")),
            port = async {self.web.lock().await.port().await} => port,
        }
    }
    pub fn with_gateway(mut self, gateway: Arc<dyn Gateway>) -> Self {
        self.gateway = Some(gateway);
        self
    }
    pub fn snapshot(&self) -> Arc<UiSessionSnapshot> {
        self.snapshot.borrow().clone()
    }
    pub async fn flush_snapshot(&self) -> io::Result<()> {
        let mut ack = self.persisted.clone();
        let persisted = ack
            .wait_for(|(saved, _)| Arc::ptr_eq(saved, &self.snapshot.borrow()))
            .await
            .map_err(io::Error::other)?;
        if let Some(e) = &persisted.1 {
            return Err(io::Error::other(e.clone()));
        }
        Ok(())
    }
    pub fn explicit_stop(&self) -> io::Result<()> {
        if self.control.is_some() {
            // Publish intent before closing SSE, not after the UI has started reconnecting.
            save(
                &self.hub.root.join("stopped.json"),
                &serde_json::to_vec(&json!({
                    "pid": std::process::id(), "startedAt": self.started, "stoppedAt": now()
                }))?,
            )?;
        }
        self.restart.send_modify(|pending| {
            *pending = false;
            self.shutdown();
        });
        Ok(())
    }
    pub fn shutdown(&self) {
        self.stop.send_replace(true);
    }
    pub fn router(&self) -> Router {
        self.routes(None)
    }
    fn routes(&self, peer: Option<PeerContext>) -> Router {
        let router = Router::new()
            .route(
                "/",
                get(|| async {
                    Json(json!({"name":"dsh-go-agent-host","version":env!("CARGO_PKG_VERSION")}))
                }),
            )
            .route("/dsh-go/v1/agent-host", any(host))
            .route("/dsh-go/v1/host", any(host))
            .route("/ping", get(host))
            .route("/dsh-go/v1/gateway", any(gateway))
            .route("/dsh-go/v1/dsh", any(dsh))
            .route(ROOT, get(list))
            .route(&format!("{ROOT}/sessions"), get(sessions))
            .route(&format!("{ROOT}/image"), get(image))
            .route(&format!("{ROOT}/channel"), get(upgrade))
            .route(&format!("{ROOT}/command"), post(command))
            .route(&format!("{ROOT}/events"), get(events))
            .route("/desktop/ui-snapshot", get(get_snapshot).put(put_snapshot))
            .route("/desktop/rooms", get(room_list).post(room_manage))
            .route("/desktop/neighbours", get(neighbours))
            .fallback(|| async { err("not-found", "no such route") })
            .method_not_allowed_fallback(|| async {
                err("method-not-allowed", "method not allowed")
            })
            .with_state(self.clone());
        if let Some(peer) = peer {
            router.layer(axum::Extension(peer))
        } else {
            router.layer(middleware::from_fn_with_state(self.clone(), authenticate))
        }
    }
    pub async fn serve_virtual_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        &self,
        stream: S,
        peer_context: PeerContext,
    ) -> Result<(), hyper::Error> {
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(stream),
                TowerToHyperService::new(self.routes(Some(peer_context))),
            )
            .with_upgrades()
            .await
    }
    pub async fn serve(&self, listener: TcpListener) -> io::Result<()> {
        if !listener.local_addr()?.ip().is_loopback() {
            return Err(io::Error::other("host requires a loopback listener"));
        }
        let mut stop = self.stop.subscribe();
        let hub = self.hub.clone();
        let service = self.clone();
        axum::serve(listener, self.router())
            .with_graceful_shutdown(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            if let Err(e) = hub.reap() {eprintln!("reap: {e}")}
                            if service.restarting() && hub.try_begin_idle_restart() {service.shutdown();}
                        },
                        _ = stop.wait_for(|s| *s) => break,
                    }
                }
                if let Err(e) = hub.shutdown().await {
                    eprintln!("shutdown: {e}")
                }
            })
            .await?;
        self.flush_snapshot().await
    }
}
pub async fn run_daemon(root: impl AsRef<Path>) -> io::Result<()> {
    run_daemon_with(root, None).await
}
pub async fn run_daemon_with(
    root: impl AsRef<Path>,
    gateway: Option<Arc<dyn Gateway>>,
) -> io::Result<()> {
    let hub = Hub::new(root.as_ref())?;
    let token = uid();
    let mut service = HostHttpService::new(hub, token.clone())?;
    service.gateway = gateway;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let meta = HostJsonV1 {
        v: 1,
        url: format!("http://{}", listener.local_addr()?),
        token,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").into(),
        build: "rust".into(),
        program: Some(dunce::canonicalize(std::env::current_exe()?)?),
        executable: Some(dunce::canonicalize(std::env::current_exe()?)?),
    };
    let path = root.as_ref().join("host.json");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    serde_json::to_writer(options.open(&path)?, &meta)?;
    let result = service.serve(listener).await;
    service.finish_web().await?;
    std::fs::remove_file(path)?;
    result
}
async fn authenticate(State(host): State<HostHttpService>, req: Request, next: Next) -> Response {
    let check = |v: &str| bool::from(host.token.as_bytes().ct_eq(v.as_bytes()));
    let headers = req.headers();
    let hdr = |key: &str| headers.get(key).and_then(|h| h.to_str().ok()).unwrap_or("");
    let unauthorized = || err("unauthorized", "authentication required").into_response();
    if req.method() == Method::GET
        && req.uri().path() == "/"
        && let Ok(Query(params)) = Query::<HashMap<String, String>>::try_from_uri(req.uri())
        && let Some(token) = params.get("token")
    {
        if !check(token) {
            return unauthorized();
        }
        return (
            StatusCode::SEE_OTHER,
            [
                ("location", "/".to_owned()),
                (
                    "set-cookie",
                    format!("dsh-go-agents-auth={token}; Path=/; HttpOnly; SameSite=Strict"),
                ),
                ("referrer-policy", "no-referrer".into()),
            ],
        )
            .into_response();
    }
    if !hdr("authorization")
        .split_once(' ')
        .is_some_and(|(scheme, v)| scheme.eq_ignore_ascii_case("bearer") && check(v))
        && !hdr("cookie").split(';').any(|p| {
            p.trim()
                .strip_prefix("dsh-go-agents-auth=")
                .is_some_and(check)
        })
    {
        return unauthorized();
    }
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .entry("cache-control")
        .or_insert(axum::http::HeaderValue::from_static("no-store"));
    response
}
impl IntoResponse for ChannelError {
    fn into_response(self) -> Response {
        let code = match self.code.as_str() {
            "unauthorized" => 401,
            "not-found" | "not-live" | "unknown-backend" => 404,
            "method-not-allowed" => 405,
            "bad-request" => 400,
            "too-large" => 413,
            "unsupported" => 501,
            "not-installed" | "stopped" => 409,
            "start-failed" | "install-failed" => 502,
            _ => 500,
        };
        (
            StatusCode::from_u16(code).expect("mapped HTTP status"),
            Json(json!({"error":self})),
        )
            .into_response()
    }
}
type Params = Query<HashMap<String, String>>;
async fn body_json(body: Body, max: usize) -> Reply {
    let bytes = to_bytes(body, max)
        .await
        .map_err(|_| err("too-large", "request too large"))?;
    serde_json::from_slice(&bytes).map_err(bad)
}
pub fn ui_executable(path: &Path) -> io::Result<std::path::PathBuf> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected absolute local UI executable file",
        )
    };
    #[cfg(windows)]
    fn local_exe(path: &Path) -> bool {
        use std::path::{Component, Prefix};
        matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && !path.as_os_str().as_encoded_bytes()[2..]
                .iter()
                .any(|c| matches!(c, 0..=31 | b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*'))
    }
    if !path.is_absolute() {
        return Err(invalid());
    }
    #[cfg(windows)]
    if !local_exe(path) {
        return Err(invalid());
    }
    let exe = dunce::canonicalize(path)
        .map_err(|e| io::Error::new(e.kind(), format!("UI executable: {e}")))?;
    #[cfg(windows)]
    if !local_exe(&exe) {
        return Err(invalid());
    }
    let meta = exe.metadata()?;
    if !meta.is_file() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(invalid());
        }
    }
    Ok(exe)
}
async fn host(
    State(host): State<HostHttpService>,
    peer: Option<axum::Extension<PeerContext>>,
    Query(q): Params,
    method: Method,
    body: Body,
) -> Result<Json<Value>, ChannelError> {
    let mut registered = false;
    let ping = method == Method::GET && q.get("ping").is_some_and(|v| v == "1");
    if method == Method::POST {
        let m = body_json(body, 4096).await?;
        let control = || {
            host.control
                .as_ref()
                .ok_or_else(|| bad("host is not installed"))
        };
        let ui_pid = || {
            m["pid"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n != 0)
        };
        match s(&m, "action") {
            "stop" => host.explicit_stop()?,
            action @ ("restart" | "restart-idle") => {
                control()?;
                host.restart.send_modify(|pending| {
                    if !*host.stop.borrow() {
                        *pending = true;
                    }
                });
                if action == "restart" || host.hub.try_begin_idle_restart() {
                    host.shutdown();
                }
            }
            "autostart" => control()?.autostart(
                m["on"]
                    .as_bool()
                    .ok_or_else(|| bad("expected boolean on"))?,
            )?,
            "" if m["autostart"].is_boolean() => control()?.autostart(m["autostart"] == true)?,
            "ui-exiting" if peer.is_none() => {
                control()?;
                if let Some(pid) = ui_pid() {
                    host.tray.lock().map_err(crate::failed)?.exiting_pid = Some(pid);
                }
            }
            "register-ui" if peer.is_none() => {
                let path = m["executable"].as_str().unwrap_or_else(|| s(&m, "exe"));
                let exe = ui_executable(Path::new(path)).map_err(bad)?;
                control()?.register_ui(&exe)?;
                if let Some(menu) = m.get("trayMenu") {
                    host.update_menu(menu)?;
                }
                let mut tray = host.tray.lock().map_err(crate::failed)?;
                if tray.exiting_pid != ui_pid() {
                    tray.exiting_pid = None;
                }
                registered = true;
            }
            "tray-menu" if peer.is_none() => {
                control()?;
                host.update_menu(&m["trayMenu"])?;
            }
            "take-tray-action" if peer.is_none() => {
                control()?;
                return Ok(Json(json!({"action":host.take_tray_action()})));
            }
            _ => return Err(bad("unknown host action")),
        }
    } else if method != Method::GET {
        return Err(err("method-not-allowed", "method not allowed"));
    }
    let mut status = if let Some(control) = &host.control {
        control.status(ping)?
    } else if ping {
        json!({})
    } else {
        json!({"installed":false,"autostart":{"supported":false,"on":false}})
    };
    status["trayOwned"] = host.tray_owned.into();
    status["v"] = 1.into();
    status["version"] = env!("CARGO_PKG_VERSION").into();
    status["build"] = "rust".into();
    status["engine"] = "rust".into();
    status["pid"] = std::process::id().into();
    status["startedAt"] = host.started.into();
    status["restarting"] = host.restarting().into();
    status["activeSessions"] = host.hub.active_sessions().into();
    status["executable"] = json!(dunce::canonicalize(std::env::current_exe()?)?);
    status["program"] = status["executable"].clone();
    if registered {
        status["pendingTrayAction"] = json!(host.take_tray_action());
    }
    Ok(Json(status))
}
async fn dsh(
    State(host): State<HostHttpService>,
    method: Method,
    body: Body,
) -> Result<Response, ChannelError> {
    let action = match method {
        Method::GET => "status",
        Method::POST => match s(&body_json(body, 4096).await?, "action") {
            "start" => "start",
            "install" => "install",
            "stop" => "stop",
            "restart" => "restart",
            _ => return Err(bad("action must be start, stop, restart or install")),
        },
        _ => return Err(err("method-not-allowed", "method not allowed")),
    };
    let _activity = host.hub.activity()?;
    if action == "status" {
        if let Ok(mut web) = host.web.try_lock() {
            return web.status(action).await.map(|v| Json(v).into_response());
        }
        return crate::web::Dsh::new(&host.hub.root)?
            .status(action)
            .await
            .map(|v| Json(v).into_response());
    }
    if matches!(action, "stop" | "restart") {
        host.web_stop.send_replace(());
    }
    let mut interrupt = host.web_stop.subscribe();
    let mut stop = host.stop.subscribe();
    let result = tokio::select! {
        _ = stop.wait_for(|s| *s) => Err(err("stopped", "host is closing")),
        _ = interrupt.changed(), if matches!(action,"start"|"restart") =>Err(err("stopped","DSH Web stopped")),
        result = async { host.web.lock().await.status(action).await } => result,
    };
    Ok(match result {
        Ok(v) => Json(v).into_response(),
        Err(e) if matches!(e.code.as_str(), "not-installed" | "stopped") => e.into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error":e}))).into_response(),
    })
}
async fn neighbours(State(host): State<HostHttpService>) -> Result<Json<Value>, ChannelError> {
    let gateway = host
        .gateway
        .ok_or_else(|| err("unsupported", "gateway not connected"))?;
    let states = gateway.states();
    let current = states.borrow();
    let devices: Vec<_> = current["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["kind"] == "computer")
        .collect();
    Ok(Json(json!({"hosts":devices})))
}
async fn gateway(
    State(host): State<HostHttpService>,
    Query(q): Params,
    method: Method,
    body: Body,
) -> Result<Response, ChannelError> {
    let gateway = host
        .gateway
        .ok_or_else(|| err("unsupported", "gateway not connected"))?;
    match method {
        Method::POST => {
            Ok(Json(gateway.command(body_json(body, 4096).await?).await?).into_response())
        }
        Method::GET => {
            let mut states = gateway.states();
            if !q.contains_key("watch") {
                return Ok(Json(states.borrow().clone()).into_response());
            }
            let mut stop = host.stop.subscribe();
            Ok(Sse::new(async_stream::stream! {
              loop{
                let msg=states.borrow_and_update().clone();
                yield Ok::<_,Infallible>(Event::default().data(msg.to_string()));
                tokio::select!{_=stop.wait_for(|s| *s)=>break,res=states.changed()=>if res.is_err(){break}}
              }
            })
            .into_response())
        }
        _ => Err(err("method-not-allowed", "method not allowed")),
    }
}
async fn get_snapshot(
    State(host): State<HostHttpService>,
) -> Result<Json<UiSessionSnapshot>, ChannelError> {
    host.flush_snapshot().await?;
    let path = host.hub.root.join("ui-snapshot.json");
    if path.try_exists()? {
        return Ok(Json(
            serde_json::from_slice(&tokio::fs::read(path).await?).map_err(crate::failed)?,
        ));
    }
    Ok(Json((*host.snapshot()).clone()))
}
async fn put_snapshot(
    State(host): State<HostHttpService>,
    body: Body,
) -> Result<Json<Value>, ChannelError> {
    let bytes = to_bytes(body, MAX)
        .await
        .map_err(|_| err("too-large", "snapshot too large"))?;
    host.snapshot
        .send_replace(Arc::new(serde_json::from_slice(&bytes).map_err(bad)?));
    Ok(Json(json!({})))
}
async fn room_list(
    State(host): State<HostHttpService>,
    Query(q): Params,
) -> Result<Json<Value>, ChannelError> {
    Ok(Json(if let Some(id) = q.get("room") {
        host.hub.rooms.view(id)?
    } else {
        host.hub.rooms.list()
    }))
}
async fn room_manage(
    State(host): State<HostHttpService>,
    body: Body,
) -> Result<Json<Value>, ChannelError> {
    let m = body_json(body, 4096).await?;
    Ok(Json(host.hub.rooms.manage(s(&m, "room"), s(&m, "action"))?))
}
async fn list(
    State(host): State<HostHttpService>,
    Query(q): Params,
) -> Result<Json<Value>, ChannelError> {
    let mut m = json!({"op":"list","refresh":q.get("refresh").is_some_and(|v|v=="1")});
    if let Some(only) = q.get("only") {
        m["only"] = serde_json::from_str(only)
            .map_err(|_| bad("only must be a JSON array of backend ids"))?
    }
    for field in ["mode", "lang"] {
        if let Some(v) = q.get(field) {
            m[field] = v.clone().into();
        }
    }
    if let Some(wsl) = q.get("wsl") {
        m["wsl"] = match wsl.as_str() {
            "1" | "true" => true,
            "0" | "false" => false,
            _ => return Err(bad("wsl must be 0 or 1")),
        }
        .into()
    }
    host.hub.list_snapshot(&m).await.map(Json)
}
async fn sessions(
    State(host): State<HostHttpService>,
    Query(q): Params,
) -> Result<Json<Value>, ChannelError> {
    let mut m = json!(q);
    m["op"] = "sessions".into();
    let mut v = host.hub.execute(&m).await?;
    v["v"] = 1.into();
    Ok(Json(v))
}
async fn image(
    State(host): State<HostHttpService>,
    Query(q): Params,
) -> Result<Response, ChannelError> {
    let m = json!(q);
    let actor = host.hub.session(s(&m, "key"))?;
    let actor = actor.lock().map_err(crate::failed)?;
    let (mime, bytes) = actor
        .files
        .images
        .get(s(&m, "id"))
        .ok_or_else(|| err("not-found", "no such image in this session"))?;
    if bytes.len() > 25 << 20 {
        return Err(err("too-large", "image too large"));
    }
    Ok((
        [
            ("content-type", mime.as_str()),
            ("cache-control", "private, max-age=3600"),
            ("x-content-type-options", "nosniff"),
        ],
        bytes.clone(),
    )
        .into_response())
}
fn reply(m: &Value, res: Reply) -> Value {
    let mut msg = match res {
        Ok(v) => json!({"ok":true,"result":v}),
        Err(e) => json!({"ok":false,"error":e}),
    };
    if let Some(id) = m.get("id") {
        msg["id"] = id.clone()
    }
    msg
}
async fn command(
    State(host): State<HostHttpService>,
    body: Body,
) -> Result<Json<Value>, ChannelError> {
    let m = body_json(body, MAX).await?;
    Ok(Json(reply(&m, host.hub.execute(&m).await)))
}
async fn events(
    State(host): State<HostHttpService>,
    Query(q): Params,
) -> Result<Response, ChannelError> {
    let mut attachment = host
        .hub
        .session(s(&json!(q), "key"))?
        .lock()
        .map_err(crate::failed)?
        .attach();
    let mut stop = host.stop.subscribe();
    Ok(Sse::new(async_stream::stream! {
        yield Ok::<_,Infallible>(Event::default().data(attachment.snapshot.to_string()));
        loop {
            let next=tokio::select!{_=stop.changed()=>break,next=attachment.events.recv()=>next};
            let Some(m)=next else{break};yield Ok(Event::default().data(m.to_string()));
        }
    })
    .into_response())
}
async fn upgrade(
    State(host): State<HostHttpService>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Some(origin) = headers.get("origin")
        && origin
            != format!(
                "http://{}",
                headers
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
            )
            .as_str()
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.read_buffer_size(4 * 1024)
        .max_frame_size(MAX)
        .max_message_size(MAX)
        .on_upgrade(move |socket| channel(host, socket))
}
struct Subscription {
    generation: u64,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.task.abort()
    }
}
// Only the socket loop owns the receiver. Until a producer is installed this
// select branch must stay pending, not wake the loop on a closed channel.
#[derive(Default)]
struct LazyQueue<T>(Option<(mpsc::UnboundedSender<T>, mpsc::UnboundedReceiver<T>)>);
impl<T> LazyQueue<T> {
    fn sender(&mut self) -> mpsc::UnboundedSender<T> {
        self.0.get_or_insert_with(mpsc::unbounded_channel).0.clone()
    }
    async fn recv(&mut self) -> Option<T> {
        match &mut self.0 {
            Some((_, rx)) => rx.recv().await,
            None => std::future::pending().await,
        }
    }
}

struct SocketState {
    active: HashMap<String, Subscription>,
    pending: HashMap<String, (u64, Value)>,
    seq: u64,
    events: LazyQueue<(String, u64, Value)>,
    peer: Option<String>,
}
impl SocketState {
    fn feed(&mut self, hub: &Hub, m: &Value) -> Option<Value> {
        let name = m[2].as_str()?.strip_prefix(&format!("{}/", hub.node.0))?;
        if let Some(key) = name.strip_prefix("s/") {
            return self.attach(hub, key, Some(m)).ok();
        }
        let mut changes = hub.rooms.changes();
        let rows = hub.rooms.feed(hub, name)?;
        let ch = m[1].clone();
        let route = format!("feed:{ch}");
        let epoch = uid();
        let batch = |epoch: &str, rows: &[Value]| {
            let entries = rows
                .iter()
                .enumerate()
                .map(|(i, e)| json!([i + 1, e]))
                .collect::<Vec<_>>();
            json!(["data",ch,entries,{"head":rows.len(),"epoch":epoch,"floor":0}])
        };
        let first = batch(&epoch, &rows);
        let mut pos = rows.len();
        let mut first_row = rows.first().cloned();
        self.seq += 1;
        let generation = self.seq;
        let events = self.events.sender();
        let hub = hub.clone();
        let name = name.to_owned();
        let tag = route.clone();
        let task = tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let frame = if let Some(rows) = hub.rooms.feed(&hub, &name) {
                    let reset = name == "hive"
                        || (name == "talk" && pos != 0 && rows.first() != first_row.as_ref());
                    first_row = rows.first().cloned();
                    if reset {
                        pos = 0
                    }
                    let entries: Vec<_> = rows
                        .iter()
                        .enumerate()
                        .skip(pos)
                        .map(|(i, e)| json!([i + 1, e]))
                        .collect();
                    pos = rows.len();
                    if entries.is_empty() {
                        continue;
                    }
                    if reset {
                        json!(["data",ch,entries,{"head":pos,"epoch":uid(),"floor":0}])
                    } else {
                        json!(["data", ch, entries])
                    }
                } else {
                    json!(["data", ch, null])
                };
                if events.send((tag.clone(), generation, frame)).is_err() {
                    break;
                }
            }
        });
        self.active.insert(route, Subscription { generation, task });
        Some(first)
    }
    fn cancel(&mut self, key: &str) -> Option<Value> {
        self.active.remove(key);
        self.pending.remove(key).map(|(_, msg)| {
            reply(
                &msg,
                Err(err(
                    "attachment-cancelled",
                    "the attachment was cancelled or replaced",
                )),
            )
        })
    }
    fn attach(&mut self, hub: &Hub, key: &str, feed: Option<&Value>) -> Reply {
        self.install(key, feed, Self::prepare(hub.session(key)?)?)
    }
    fn prepare(actor: Session) -> Result<Attachment, ChannelError> {
        let mut a = actor.lock().map_err(crate::failed)?;
        if a.closed {
            return Err(err(
                "attachment-cancelled",
                "the attachment was cancelled or replaced",
            ));
        }
        // Copy through H and install the reader under the same writer lock. Only the socket loop
        // writes frames, so the reader's first event cannot overtake the reply.
        Ok(a.attach())
    }
    fn install(&mut self, key: &str, feed: Option<&Value>, mut attachment: Attachment) -> Reply {
        let mut pos = attachment.high_water;
        let epoch = attachment.snapshot["instanceId"].clone();
        self.seq += 1;
        let generation = self.seq;
        let tx = self.events.sender();
        let name = feed.map_or_else(|| key.to_owned(), |m| format!("feed:{}", m[1]));
        let route = name.clone();
        let channel = feed.map(|m| m[1].clone());
        let task = tokio::spawn(async move {
            while let Some(m) = attachment.events.recv().await {
                let msg = if let Some(ch) = &channel {
                    if m["op"] == "closed" {
                        json!(["data", ch, null])
                    } else {
                        let entries = m["events"]
                            .as_array()
                            .expect("event list")
                            .iter()
                            .map(|e| {
                                pos += 1;
                                json!([pos, e])
                            })
                            .collect::<Vec<_>>();
                        json!(["data", ch, entries])
                    }
                } else {
                    m
                };
                if tx.send((route.clone(), generation, msg)).is_err() {
                    break;
                }
            }
        });
        self.active.insert(name, Subscription { generation, task });
        if let Some(m) = feed {
            let after = if m[3]["epoch"] == epoch {
                m[3]["after"].as_u64().unwrap_or(0)
            } else {
                0
            };
            let entries = attachment.snapshot["events"]
                .as_array()
                .expect("snapshot events")
                .iter()
                .enumerate()
                .skip(after as usize)
                .map(|(i, e)| json!([i + 1, e]))
                .collect::<Vec<_>>();
            return Ok(
                json!(["data",m[1],entries,{"head":attachment.high_water,"epoch":epoch,"floor":0}]),
            );
        }
        Ok(attachment.snapshot)
    }
}
async fn send(ws: &mut WebSocket, v: Value) -> bool {
    ws.send(Message::Text(v.to_string().into())).await.is_ok()
}
async fn gateway_status(hub: &Hub, request: &Value) -> String {
    #[derive(serde::Serialize)]
    struct Status<'a> {
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ChannelError>,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a Value>,
    }
    // Hub owns admission and the channel lock. Its dispatcher copies params,
    // so only pass the parameterless operation, never the client's payload.
    static STATUS: std::sync::LazyLock<Value> =
        std::sync::LazyLock::new(|| json!({"op":"gateway-status"}));
    let reply = match crate::commands::validate(request) {
        Ok(_) => hub.dispatch_async(&STATUS, None).await,
        Err(e) => Err(e),
    };
    let (result, error) = match reply {
        Ok(value) => (Some(value), None),
        Err(e) => (None, Some(e)),
    };
    serde_json::to_string(&Status {
        ok: result.is_some(),
        result,
        error,
        id: request.get("id"),
    })
    .expect("JSON status")
}
async fn channel(host: HostHttpService, mut ws: WebSocket) {
    let mut stop = host.stop.subscribe();
    let mut push = LazyQueue::default();
    let mut jobs = JoinSet::<(u64, Value, Reply, bool)>::new();
    let mut preparing = JoinSet::new();
    let mut state = SocketState {
        active: HashMap::new(),
        pending: HashMap::new(),
        seq: 0,
        events: LazyQueue::default(),
        peer: None,
    };
    if !send(&mut ws, json!({"op":"ready","v":1})).await {
        return;
    }
    loop {
        tokio::select! {
            _ = stop.changed() => {
                break;
            },
            Some((name,generation,msg)) = state.events.recv() => {
                if state
                    .active
                    .get(&name)
                    .is_some_and(|sub| sub.generation == generation)
                {
                    if msg["op"] == "closed" {
                        state.active.remove(&name);
                    }
                    if !send(&mut ws, msg).await {
                        break;
                    }
                }
            },
            Some(msg) = push.recv() => {
                if !send(&mut ws, msg).await {
                    break;
                }
            },
            frame = ws.recv() => {
                let text = match frame {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Binary(_))) => {
                        let _ = ws
                            .send(Message::Close(Some(CloseFrame {
                                code: 1003,
                                reason: "binary frames are not supported".into(),
                            })))
                            .await;
                        break;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => break,
                };
                let Ok(m) = serde_json::from_str::<Value>(&text) else {
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code: 1002,
                            reason: "invalid agents channel message".into(),
                        })))
                        .await;
                    break;
                };
                if m.is_array() {
                    if state.peer.is_some() {
                        match m[0].as_str() {
                            Some("close") => {
                                state.active.remove(&format!("feed:{}", m[1]));
                            }
                            Some("open") => {
                                let msg = state.feed(&host.hub,&m)
                                    .unwrap_or_else(|| json!(["data", m[1], null]));
                                if !send(&mut ws, msg).await {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                let op = s(&m, "op");
                let key = s(&m, "key");
                let attach = op == "attach" && m["feed"] != true;
                if (attach || matches!(op, "detach" | "close"))
                    && let Some(cancelled) = state.cancel(key)
                    && !send(&mut ws, cancelled).await
                {
                    break;
                }
                state.seq += 1;
                let seq = state.seq;
                if attach {
                    state.pending.insert(key.into(), (seq, m.clone()));
                    let actor=host.hub.session(key);
                    preparing.spawn_blocking(move || (seq, m, actor.and_then(SocketState::prepare)));
                    continue;
                }
                if op == "gateway-status" {
                    let reply = tokio::select! {
                        _ = stop.changed() => break,
                        reply = Box::pin(gateway_status(&host.hub, &m)) => reply,
                    };
                    if ws.send(Message::Text(reply.into())).await.is_err() { break; }
                    continue;
                }
                if matches!(op, "close" | "detach" | "link") {
                    let result = Box::pin(host.hub.execute(&m)).await;
                    let linked = op == "link" && result.is_ok();
                    if !send(&mut ws, reply(&m, result)).await {
                        break;
                    }
                    if linked {
                        state.peer = Some(s(&m, "node").into());
                        if !send(
                            &mut ws,
                            json!(["node", host.hub.node, seq, [m["node"]], host.started]),
                        )
                        .await
                        {
                            break;
                        }
                    }
                    continue;
                }
                let hub = host.hub.clone();
                let progress = (op == "install").then(|| push.sender());
                jobs.spawn(async move {
                    let cached = hub.cached_sessions(&m).await;
                    let hot = cached.is_some();
                    let result = match cached {
                        Some(rows) => Ok(rows),
                        None => hub.dispatch_async(&m, progress).await,
                    };
                    (seq, m, result, hot)
                });
            },
            Some(job) = preparing.join_next() => {
                let Ok((seq, m, attachment)) = job else { break };
                let key=s(&m,"key");
                if state.pending.get(key).is_none_or(|(n, _)| *n != seq) {continue;}
                state.pending.remove(key);
                let res=attachment.and_then(|a|state.install(key,None,a));
                if !send(&mut ws,reply(&m,res)).await {break;}
            },
            Some(job) = jobs.join_next() => {
                let Ok((_, m, mut res, hot)) = job else { break };
                if m["op"] == "open"
                    && m["feed"] != true
                    && let Ok(view) = &res
                {
                    res = state.attach(&host.hub, s(view, "key"), None)
                }
                if !send(&mut ws, reply(&m, res)).await {
                    break;
                }
                if hot {
                    let hub = host.hub.clone();
                    let push = push.sender();
                    tokio::spawn(async move {
                        let result = tokio::select! {
                            _ = push.closed() => return,
                            result = hub.dispatch_async(&m, None) => result,
                        };
                        match result {
                            Ok(rows) => { let _ = push.send(json!({"op":"sessions","backend":m["backend"],"cwd":m["cwd"],"sessions":rows["sessions"]})); }
                            Err(error) => eprintln!("refresh Codex sessions: {error}"),
                        }
                    });
                }
            },
        }
    }
}

pub fn daemon_main(root: impl AsRef<Path>) -> io::Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run_daemon(root))
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    struct Control;
    impl HostControl for Control {
        fn status(&self, _: bool) -> io::Result<Value> {
            Ok(json!({}))
        }
        fn autostart(&self, _: bool) -> io::Result<()> {
            unreachable!()
        }
        fn register_ui(&self, _: &Path) -> io::Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn host_status_without_controller_reports_no_tray() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::simulation(dir.path()).unwrap();
        let service = HostHttpService::new(hub, "fixture".into()).unwrap();
        let status = host(
            State(service),
            None,
            Query(HashMap::new()),
            Method::GET,
            Body::empty(),
        )
        .await
        .unwrap();
        assert_eq!(status["trayOwned"], false);
    }

    #[tokio::test]
    async fn restart_idle_reads_body_before_deciding_and_seals_admission() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::simulation(dir.path()).unwrap();
        let open =
            json!({"op":"open","backend":"mock","target":{"kind":"create","cwd":dir.path()}});
        let key = hub.execute(&open).await.unwrap()["key"].clone();
        let session = hub.session(key.as_str().unwrap()).unwrap();
        let service = HostHttpService::new(hub.clone(), "fixture".into())
            .unwrap()
            .with_control(Arc::new(Control));
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let body = Body::from_stream(futures_util::stream::once(rx));
        let request = |body| {
            host(
                State(service.clone()),
                None,
                Query(HashMap::new()),
                Method::POST,
                body,
            )
        };
        let mut pending = std::pin::pin!(request(body));
        assert!(futures_util::poll!(&mut pending).is_pending());
        let submit =
            json!({"op":"submit","key":key,"input":{"clientMessageId":"busy","text":"!hang"}});
        hub.execute(&submit).await.unwrap();
        let action = json!({"action":"restart-idle"}).to_string();
        tx.send(action.clone()).unwrap();
        let reply = pending.await.unwrap();
        assert_eq!(reply["activeSessions"], 1);
        assert!(service.restarting());
        assert!(!*service.stop.borrow());
        assert_eq!(hub.active_sessions(), 1);
        assert!(!session.lock().unwrap().closed);
        hub.close(key.as_str().unwrap()).unwrap();
        let idle = hub.open(open.clone(), false).await.unwrap();
        let attached = hub.session(&idle).unwrap();
        let _ = request(Body::from(action)).await.unwrap();
        assert!(*service.stop.borrow());
        assert!(attached.lock().unwrap().submit(&submit).is_err());
        assert!(hub.open(open, false).await.is_err());
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    #[tokio::test]
    async fn json_decodes_after_multibyte_chunks_are_reassembled() -> Result<(), ChannelError> {
        let bytes = r#"{"text":"中文😀"}"#.as_bytes();
        let chunks = vec![
            bytes[..11].to_vec(),
            bytes[11..13].to_vec(),
            bytes[13..].to_vec(),
        ];
        let body = Body::from_stream(futures_util::stream::iter(
            chunks.into_iter().map(Ok::<_, std::io::Error>),
        ));
        let value = body_json(body, 1024).await?;
        assert_eq!(value["text"], "中文😀");
        Ok(())
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    #[tokio::test]
    async fn no_queue_before_first_sender_and_disconnect_releases_producers() {
        use futures_util::FutureExt;
        let mut queue = LazyQueue::<u64>::default();
        assert!(queue.recv().now_or_never().is_none());
        assert!(queue.0.is_none());
        let tx = queue.sender();
        let other = queue.sender();
        assert!(tx.same_channel(&other));
        tx.send(1).unwrap();
        other.send(2).unwrap();
        assert_eq!(queue.recv().await, Some(1));
        assert_eq!(queue.recv().await, Some(2));
        drop(queue);
        assert!(other.is_closed());
        assert!(tx.send(3).is_err());
    }
}
