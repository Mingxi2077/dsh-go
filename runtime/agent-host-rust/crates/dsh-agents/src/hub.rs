use crate::{
    AgentOp, ChannelError, Reply,
    catalog::Catalog,
    drivers::{self, Spec},
    err, failed,
    login::Login,
    peers::{Loan, PeerServer, Peers, Remote},
    rooms::RoomsCoordinator,
    s,
    session::{Session, SessionActor},
};
use dsh_storage::{CoreStore, Mutation, Table};
use dsh_types::{HiveNodeId, InstanceId};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    },
};
use tokio::sync::{Notify, OnceCell};
pub struct SlotManager {
    limit: AtomicUsize,
    used: AtomicUsize,
    notify: Notify,
}
impl SlotManager {
    pub fn new(n: usize) -> Self {
        Self {
            limit: n.into(),
            used: 0.into(),
            notify: Notify::new(),
        }
    }
    pub fn resize(&self, n: usize) {
        self.limit.store(n, SeqCst);
        self.notify.notify_waiters()
    }
    pub(crate) async fn acquire(self: &Arc<Self>, wait: bool) -> Result<Slot, ChannelError> {
        loop {
            let mut wake = Box::pin(self.notify.notified());
            wake.as_mut().enable();
            if self
                .used
                .try_update(SeqCst, SeqCst, |used| {
                    (used < self.limit.load(SeqCst)).then_some(used + 1)
                })
                .is_ok()
            {
                return Ok(Slot(self.clone()));
            }
            if !wait {
                return Err(err(
                    "too-many-sessions",
                    format!(
                        "at most {} agent sessions can run on this host at once",
                        self.limit.load(SeqCst)
                    ),
                ));
            }
            wake.await
        }
    }
}
pub(crate) struct Slot(Arc<SlotManager>);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, SeqCst);
        self.0.notify.notify_waiters()
    }
}
struct Live {
    actor: Session,
    _permit: Slot,
    _loan: Option<Loan>,
}
pub struct Inner {
    pub root: PathBuf,
    pub node: HiveNodeId,
    pub slots: Arc<SlotManager>,
    pub peers: Peers,
    pub rooms: RoomsCoordinator,
    pub remote: Option<Arc<dyn Remote>>,
    pub catalog: Mutex<Catalog>,
    pub login: Login,
    live: Mutex<BTreeMap<String, Live>>,
    pending: crate::files::PendingDeletes,
    pub(crate) draining: AtomicBool,
    history: crate::history::History,
    backend_history: tokio::sync::Mutex<BTreeMap<String, Value>>,
    resume_locks: Mutex<BTreeMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    next: AtomicU64,
    pool: drivers::codex::Pool,
    peer_server: OnceCell<PeerServer>,
}
#[derive(Clone)]
pub struct Hub(pub(crate) Arc<Inner>);
impl std::ops::Deref for Hub {
    type Target = Inner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Hub {
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::build(root.as_ref(), false, None)
    }
    pub fn desktop(
        root: &Path,
        store: CoreStore,
        host: dsh_types::HiveHostId,
    ) -> std::io::Result<Self> {
        Self::build(root, false, Some((store, host)))
    }
    pub fn simulation(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::build(root.as_ref(), true, None)
    }
    pub fn with_remote(mut self, remote: Arc<dyn Remote>) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .remote = Some(remote);
        self
    }
    fn build(
        root: &Path,
        mock: bool,
        desktop: Option<(CoreStore, dsh_types::HiveHostId)>,
    ) -> std::io::Result<Self> {
        let mut catalog = Catalog::new(root.into(), mock)?;
        let rooms = if let Some((store, host)) = desktop {
            catalog.set_vault(Arc::new(dsh_os::CredentialVault::new(
                &root.join("credentials"),
            )));
            if !root.join("agents.json").try_exists()? {
                catalog.import(&store)?;
            }
            let mut rooms = RoomsCoordinator::with_host(root, host)?;
            rooms.restore(store)?;
            rooms
        } else {
            RoomsCoordinator::new(root)?
        };
        let (history, next) = crate::history::History::open(root)?;
        let n = catalog.config["settings"]["maxLive"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid settings.maxLive")
            })?;
        Ok(Self(Arc::new(Inner {
            root: root.into(),
            node: HiveNodeId::for_boot().map_err(std::io::Error::other)?,
            rooms,
            catalog: Mutex::new(catalog),
            slots: Arc::new(SlotManager::new(n)),
            peers: Peers::default(),
            remote: None,
            live: Default::default(),
            pending: Default::default(),
            draining: false.into(),
            resume_locks: Default::default(),
            next: AtomicU64::new(next),
            history,
            backend_history: Default::default(),
            login: Login::default(),
            pool: Default::default(),
            peer_server: OnceCell::new(),
        })))
    }
    pub fn session(&self, key: &str) -> Result<Session, ChannelError> {
        self.live
            .lock()
            .unwrap()
            .get(key)
            .map(|l| l.actor.clone())
            .ok_or_else(|| err("not-live", "this session is no longer running on the host"))
    }
    pub fn spec(
        &self,
        id: &str,
        cwd: PathBuf,
        resume: Option<String>,
    ) -> Result<Spec, ChannelError> {
        self.catalog.lock().unwrap().spec(id, cwd, resume)
    }
    pub(crate) fn try_begin_idle_restart(&self) -> bool {
        // Keep the map and every actor locked through the admission change: a channel
        // may already hold an actor handle without needing another map lookup.
        let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let actors: Vec<_> = live
            .values()
            .map(|l| l.actor.lock().unwrap_or_else(|e| e.into_inner()))
            .collect();
        if actors.iter().any(|actor| !actor.idle()) {
            return false;
        }
        self.draining.store(true, SeqCst);
        true
    }
    pub fn active_sessions(&self) -> usize {
        self.live
            .lock()
            .unwrap()
            .values()
            .filter(|l| !l.actor.lock().unwrap().idle())
            .count()
    }
    pub fn live(&self) -> Value {
        Value::Array(
            self.live
                .lock()
                .unwrap()
                .values()
                .map(|l| l.actor.lock().unwrap().describe())
                .collect(),
        )
    }
    pub async fn peer_server(&self) -> std::io::Result<&PeerServer> {
        self.peer_server
            .get_or_try_init(|| PeerServer::start(self))
            .await
    }
    pub async fn open(&self, m: Value, wait: bool) -> Result<String, ChannelError> {
        self.open_inner(m, wait, None).await
    }
    pub(crate) async fn open_reserved(&self, m: Value, slot: Slot) -> Result<String, ChannelError> {
        self.open_inner(m, true, Some(slot)).await
    }
    async fn open_inner(
        &self,
        m: Value,
        wait: bool,
        reserved: Option<Slot>,
    ) -> Result<String, ChannelError> {
        if self.draining.load(SeqCst) {
            return Err(err("disposed", "host is restarting"));
        }
        let backend = s(&m, "backend");
        let tgt = &m["target"];
        let resume = (tgt["kind"] == "resume").then(|| s(tgt, "sessionId").to_owned());
        let _resuming = if let Some(id) = &resume {
            let key = format!("{backend}/{id}");
            let lock = {
                let mut locks = self.resume_locks.lock().unwrap();
                locks.retain(|_, lock| lock.strong_count() > 0);
                let lock = locks.entry(key.clone()).or_default();
                let gate = lock.upgrade().unwrap_or_default();
                *lock = Arc::downgrade(&gate);
                gate
            };
            let guard = lock.lock_owned().await;
            if self.session(&key).is_ok() {
                return Ok(key);
            }
            Some(guard)
        } else {
            None
        };
        let cwd = crate::commands::folder(tgt)?;
        let mut spec = self
            .catalog
            .lock()
            .unwrap()
            .launch_spec(backend, cwd.clone(), resume)?;
        let mut defaults = self.catalog.lock().unwrap().config["defaults"][backend].clone();
        if defaults.is_null() {
            defaults = json!({})
        }
        if let Some(mode) = m["mode"].as_str() {
            defaults["mode"] = mode.into()
        }
        if backend == "codex" {
            let mode = defaults["mode"]
                .as_str()
                .map(drivers::codex::mode_id)
                .transpose()?;
            spec.mode = mode.map(str::to_owned);
            if let Some(mode) = &spec.mode {
                defaults["mode"] = mode.clone().into();
            }
        }
        if !wait && self.slots.used.load(SeqCst) >= self.slots.limit.load(SeqCst) {
            self.retire_idle(None)?;
        }
        let permit = match reserved {
            Some(slot) => slot,
            None => self.slots.acquire(wait).await?,
        };
        let loan = if backend != "mock" {
            let loan = self.peer_server().await?.lend(&self.root.join("peers"))?;
            spec.mcp = Some(
                json!({"name":"peers","command":std::env::current_exe()?,"args":["peers-mcp",loan.config],"env":[]}),
            );
            Some(loan)
        } else {
            None
        };
        let resuming = spec.resume.is_some();
        let driver = drivers::open(spec, &self.pool).await?;
        let id = InstanceId(self.next.fetch_add(1, SeqCst));
        let actor = SessionActor::start(id, backend.into(), cwd, driver, defaults);
        {
            let mut session = actor.lock().map_err(failed)?;
            session.hub = Arc::downgrade(&self.0);
            session.files.pending = self.pending.clone();
        }
        let key = actor.lock().unwrap().key.clone();
        if resuming && let Some(snapshot) = self.history.get(&key)? {
            actor.lock().unwrap().seed(snapshot);
        }
        if let Some(l) = &loan {
            l.bind(&key)
        }
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        if self.draining.load(SeqCst) {
            actor.lock().unwrap_or_else(|e| e.into_inner()).close();
            return Err(err("disposed", "host is restarting"));
        }
        live.entry(key.clone()).or_insert(Live {
            actor,
            _permit: permit,
            _loan: loan,
        });
        Ok(key)
    }
    fn retire_idle(&self, cutoff: Option<u64>) -> std::io::Result<()> {
        let mut live = self.live.lock().unwrap();
        let mut candidates = live
            .iter()
            .filter_map(|(k, l)| {
                let a = l.actor.lock().unwrap();
                (a.idle() && a.detached() && cutoff.is_none_or(|t| a.touched <= t))
                    .then(|| (a.touched, k.clone()))
            })
            .collect::<Vec<_>>();
        candidates.sort();
        for (stamp, key) in candidates {
            let session = live[&key].actor.clone();
            let mut actor = session.lock().unwrap();
            if actor.touched != stamp || !actor.idle() || !actor.detached() {
                continue;
            }
            self.retire(&mut actor)?;
            live.remove(&key);
            if cutoff.is_none() {
                break;
            }
        }
        Ok(())
    }
    pub fn reap(&self) -> std::io::Result<()> {
        self.pending.retry();
        let minutes = self.catalog.lock().unwrap().config["settings"]["idleMinutes"]
            .as_u64()
            .unwrap();
        self.retire_idle(Some(crate::now().saturating_sub(minutes * 60000)))
    }
    fn retire(&self, actor: &mut SessionActor) -> std::io::Result<()> {
        self.history.save(actor)?;
        actor.close();
        if let Some(server) = self.peer_server.get() {
            server.revoke(&actor.key)
        }
        self.peers.close(&actor.key);
        Ok(())
    }
    async fn close_and_wait(&self, key: &str) -> std::io::Result<()> {
        let pending = self.retire_key(key)?;
        if let Some(rx) = pending {
            rx.await.map_err(std::io::Error::other)??;
        }
        Ok(())
    }
    pub fn close(&self, key: &str) -> std::io::Result<()> {
        self.retire_key(key).map(drop)
    }
    fn retire_key(
        &self,
        key: &str,
    ) -> std::io::Result<Option<tokio::sync::oneshot::Receiver<std::io::Result<()>>>> {
        let mut live = self.live.lock().unwrap();
        if let Some(session) = live.get(key) {
            let mut actor = session
                .actor
                .lock()
                .map_err(|_| std::io::Error::other("session lock poisoned"))?;
            self.retire(&mut actor)?;
            let shutdown = actor.shutdown.take();
            drop(actor);
            live.remove(key);
            return Ok(shutdown);
        }
        Ok(None)
    }
    pub(crate) async fn cached_sessions(&self, m: &Value) -> Option<Value> {
        if m["op"] != "sessions" || m["backend"] != "codex" || m["cached"] != true {
            return None;
        }
        self.backend_history
            .lock()
            .await
            .get(history_scope(m).unwrap_or_default())
            .map(|rows| json!({"sessions":rows}))
    }
    pub(crate) async fn set_mode(&self, key: &str, request: &Value) -> Reply {
        let actor = self.session(key)?;
        let controls = actor.lock().unwrap().codex.clone();
        let accepted = if let Some(controls) = controls {
            controls.command(AgentOp::Mode, request).await?
        } else {
            request.clone()
        };
        actor
            .lock()
            .map_err(failed)?
            .command(AgentOp::Mode, &accepted)
    }
    async fn history(&self, backend: &str, m: &Value) -> Reply {
        let cwd = history_scope(m);
        let spec = self.spec(
            backend,
            cwd.map_or_else(|| self.root.clone(), PathBuf::from),
            None,
        )?;
        let limit = m["limit"].as_u64().unwrap_or(200).clamp(1, 1000) as usize;
        if backend == "codex" {
            if m["op"] == "preview" {
                return tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    self.pool.preview(&spec, s(m, "sessionId"), limit),
                )
                .await
                .map_err(failed)?;
            }
            let scope = cwd.unwrap_or_default();
            let rows = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                self.pool.sessions(&spec, cwd),
            )
            .await
            .map_err(failed)??;
            self.backend_history
                .lock()
                .await
                .insert(scope.into(), rows.clone());
            return Ok(json!({"sessions":rows}));
        }
        let native = if backend == "claude" {
            let cwd = cwd.map(str::to_owned);
            let id = (m["op"] == "preview").then(|| s(m, "sessionId").to_owned());
            Some(
                tokio::task::spawn_blocking(move || {
                    crate::claude_history::query(cwd.as_deref(), id.as_deref(), limit)
                })
                .await
                .map_err(failed)??,
            )
        } else {
            None
        };
        if m["op"] == "preview" {
            if let Some(native) = native.filter(|v| !v.is_null()) {
                return Ok(native);
            }
            let key = format!("{backend}/{}", s(m, "sessionId"));
            let view = if let Ok(actor) = self.session(&key) {
                actor.lock().unwrap().snapshot(None)
            } else {
                let Some(view) = self.history.get(&key)? else {
                    return Ok(Value::Null);
                };
                view
            };
            let log = view["events"]
                .as_array()
                .ok_or_else(|| crate::failed("invalid session events"))?;
            let offset = log.len().saturating_sub(limit);
            return Ok(json!({"events":&log[offset..],"hasEarlier":offset>0}));
        }
        let mut saved = self.history.list()?;
        for (key, l) in self.live.lock().unwrap().iter() {
            saved.insert(key.clone(), l.actor.lock().unwrap().describe());
        }
        let mut rows = native
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .map(|v| (s(&v, "id").to_owned(), v))
            .collect::<BTreeMap<_, _>>();
        for v in saved
            .values()
            .filter(|v| v["backendId"] == backend && cwd.is_none_or(|cwd| v["cwd"] == cwd))
        {
            rows.entry(s(v, "sessionId").into()).or_insert_with(|| {
                let mut row = json!({"id":v["sessionId"],"cwd":v["cwd"],"title":s(v,"title")});
                for key in ["createdAt", "updatedAt", "model"] {
                    if let Some(value) = v.get(key) {
                        row[key] = value.clone();
                    }
                }
                row
            });
        }
        let mut rows = rows.into_values().collect::<Vec<_>>();
        rows.sort_by_key(|row| std::cmp::Reverse(row["updatedAt"].as_u64().unwrap_or_default()));
        Ok(json!({"sessions":rows}))
    }
    pub async fn execute(&self, m: &Value) -> Reply {
        if let Some(rows) = self.cached_sessions(m).await {
            return Ok(rows);
        }
        self.dispatch_async(m, None).await
    }
    pub async fn dispatch_async(
        &self,
        m: &Value,
        push: Option<tokio::sync::mpsc::UnboundedSender<Value>>,
    ) -> Reply {
        use AgentOp::*;
        let op = crate::commands::validate(m)?;
        let key = s(m, "key");
        let backend = s(m, "backend");
        if op == Mode {
            return self.set_mode(key, m).await;
        }
        if matches!(
            op,
            Account | Rename | Goal | Compact | McpReconnect | Model | Effort
        ) {
            let actor = self.session(key)?;
            let controls = actor.lock().unwrap().codex.clone();
            if let Some(controls) = controls {
                let result = controls.command(op, m).await?;
                if op == Account {
                    return Ok(result);
                }
                return actor.lock().map_err(crate::failed)?.command(op, m);
            }
        }
        let result = match op {
            List => {
                let backends = self.catalog.lock().unwrap().list(m)?;
                json!({"live":self.live(),"backends":backends})
            }
            Settings | PeerDefaults | CustomAgents | CustomAgentAdd | CustomAgentRemove
            | ApiKeys | ApiKeySave | ApiKeyUse | ApiKeyRemove | Channels | ChannelSave
            | ChannelUse | ChannelRemove | ChannelDsh => {
                let mut c = self.catalog.lock().unwrap();
                let result = c.change(op, m)?;
                if op == Settings {
                    self.slots
                        .resize(result["maxLive"].as_u64().unwrap() as usize)
                }
                result
            }
            ChannelModels => {
                let source = self.catalog.lock().unwrap().model_source(m)?;
                crate::catalog::models(source).await?
            }
            RoomOpen | RoomSay | RoomFile | RoomMade | RoomAdd | RoomAssign | RoomAnswer
            | RoomStop => self.rooms.command(self, op, m)?,
            RoomSeatMode => self.rooms.seat_mode(self, m).await?,
            Sessions | Preview => self.history(backend, m).await?,
            Install => {
                crate::install::install(backend, |mut event| {
                    if let Some(tx) = &push {
                        event["op"] = "install-progress".into();
                        event["requestId"] = m["id"].clone();
                        event["backend"] = backend.into();
                        let _ = tx.send(event);
                    }
                })
                .await?
            }
            Auth if m.get("backend").is_some() => self.login.auth(m).await?,
            Open | Attach => {
                let key = if op == Open {
                    self.open(m.clone(), false).await?
                } else {
                    key.into()
                };
                self.session(&key)?
                    .lock()
                    .unwrap()
                    .snapshot((m["feed"] == true).then_some(&self.node.0))
            }
            Close => {
                self.close_and_wait(key).await?;
                json!({})
            }
            CloseAll => {
                let keys: Vec<_> = self
                    .live
                    .lock()
                    .unwrap()
                    .keys()
                    .filter(|key| backend.is_empty() || key.starts_with(&format!("{backend}/")))
                    .cloned()
                    .collect();
                let mut failure = None;
                for k in &keys {
                    if let Err(e) = self.close_and_wait(k).await {
                        failure.get_or_insert(e);
                    }
                }
                if let Some(e) = failure {
                    return Err(e.into());
                }
                json!({"closed":keys.len()})
            }
            Submit => {
                let actor = self.session(key)?;
                let (reply, pending) = {
                    let mut actor = actor.lock().unwrap();
                    let reply = actor.command(op, m)?;
                    let pending = actor.delivery(s(&m["input"], "clientMessageId"));
                    (reply, pending)
                };
                if let Some(mut pending) = pending {
                    pending
                        .wait_for(|r| r.is_some())
                        .await
                        .map_err(failed)?
                        .clone()
                        .unwrap()?
                } else {
                    reply
                }
            }
            Cancel => {
                let mut rx = self.session(key)?.lock().unwrap().cancel(m)?;
                rx.wait_for(|v| v.get("outcome").is_some())
                    .await
                    .map_err(failed)?
                    .clone()
            }
            Link => json!({"node":self.node,"v":1}),
            Detach => json!({}),
            AskAnswer if self.session(key).is_err() => json!({"already":true}),
            Permission | Question | AskAnswer | Submission | Capabilities | Handoff | Model
            | Mode | Effort | Compact | Init | Context | Goal | SubagentStop | SubagentHistory
            | McpReconnect | McpToggle | Rename | TaskStop | TaskOutput | Account | Commands
            | Inventory | InstructionFile | InstructionFileSave | PutFile | Auth => {
                self.session(key)?.lock().unwrap().command(op, m)?
            }
        };
        if matches!(op, Handoff | SubagentHistory | RoomMade | RoomFile)
            && json!({"id":m["id"],"ok":true,"result":result})
                .to_string()
                .len()
                > crate::commands::MAX
        {
            return Err(err(
                match op {
                    Handoff => "handoff-too-large",
                    SubagentHistory => "subagent-history-too-large",
                    _ => "too-large",
                },
                "reply exceeds the channel message limit",
            ));
        }
        Ok(result)
    }
}

/// Synchronous desktop adapter. Keep one runtime alive across calls so closing the
/// caller's connection cannot drop an in-progress turn.
pub struct AgentHub {
    pub hub: Hub,
    runtime: tokio::runtime::Runtime,
    pending: Mutation,
    active: BTreeMap<u64, u64>,
}
impl AgentHub {
    pub fn new(hub: Hub) -> std::io::Result<Self> {
        Ok(Self {
            hub,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?,
            pending: Mutation::default(),
            active: BTreeMap::new(),
        })
    }
    fn collect(&mut self) {
        let mut current = BTreeMap::new();
        for live in self.hub.live.lock().unwrap().values() {
            let actor = live.actor.lock().unwrap();
            if let Some(n) = actor.active()["turnToken"].as_u64() {
                current.insert(actor.instance.0, n);
                if self.active.get(&actor.instance.0) != Some(&n) {
                    self.pending.put(
                        Table::Meta,
                        format!("turn/{}", actor.instance.0),
                        json!({"key":actor.key,"token":n}),
                    );
                }
            }
        }
        for id in self.active.keys().filter(|id| !current.contains_key(id)) {
            self.pending.delete(Table::Meta, format!("turn/{id}"));
        }
        self.active = current;
    }
    pub fn flush(&mut self, store: &CoreStore) -> std::io::Result<()> {
        self.collect();
        let _ = store
            .commit(self.pending.clone())
            .map_err(std::io::Error::other)?;
        self.pending = Mutation::default();
        Ok(())
    }
}
impl crate::AgentChannel for AgentHub {
    fn dispatch(&mut self, op: AgentOp, mut fields: serde_json::Map<String, Value>) -> Reply {
        fields.insert("op".into(), op.as_str().into());
        let result = self
            .runtime
            .block_on(self.hub.execute(&Value::Object(fields)));
        self.collect();
        result
    }
}
impl crate::AgentHub for AgentHub {
    fn restore(&mut self, store: &CoreStore) -> std::io::Result<()> {
        // Interrupted external requests cannot be replayed safely.
        for (key, _) in store.rows(Table::Meta).map_err(std::io::Error::other)? {
            if let Some(id) = key.strip_prefix("turn/") {
                self.hub.next.fetch_max(
                    id.parse::<u64>().map_err(std::io::Error::other)? + 1,
                    SeqCst,
                );
                self.pending.delete(Table::Meta, key);
            }
        }
        Ok(())
    }
    fn pending_changes(&self) -> &Mutation {
        &self.pending
    }
    fn cancel(
        &mut self,
        instance: InstanceId,
        turn: dsh_types::TurnToken,
    ) -> Result<(), ChannelError> {
        let key = self
            .hub
            .live
            .lock()
            .unwrap()
            .iter()
            .find(|(_, live)| live.actor.lock().unwrap().instance == instance)
            .map(|(k, _)| k.clone())
            .ok_or_else(|| err("not-live", "this session is no longer running on the host"))?;
        let msg = json!({"op":"cancel","key":key,"target":{"instanceId":instance.0.to_string(),"turnToken":turn}});
        self.runtime.block_on(self.hub.execute(&msg))?;
        self.collect();
        Ok(())
    }
}

fn history_scope(m: &Value) -> Option<&str> {
    m["cwd"]
        .as_str()
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 4096)
}

#[cfg(test)]
mod slot_tests {
    use super::*;
    #[tokio::test]
    async fn resizing_wakes_waiters_without_releasing_a_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        let slots = Arc::new(SlotManager::new(1));
        let _first = slots
            .clone()
            .acquire(true)
            .await
            .map_err(std::io::Error::other)?;
        let waiting = {
            let slots = slots.clone();
            tokio::spawn(async move { slots.acquire(true).await })
        };
        tokio::task::yield_now().await;
        slots.resize(2);
        let _second = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .map_err(|_| std::io::Error::other("slot wake timeout"))??;
        Ok(())
    }
}
