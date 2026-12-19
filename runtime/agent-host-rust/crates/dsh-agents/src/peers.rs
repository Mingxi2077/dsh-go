use crate::{
    ChannelError, Reply, bad, err, failed,
    files::save,
    hub::{Hub, Inner},
    s, uid,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::{Notify, watch};
#[derive(Default, Debug)]
struct Budget {
    spent: u32,
    reserved: u32,
    lent: u32,
}
#[derive(Clone, Debug)]
pub struct AskRoot {
    limit: u32,
    budget: Arc<Mutex<Budget>>,
}
impl Default for AskRoot {
    fn default() -> Self {
        Self::new(20)
    }
}
impl AskRoot {
    fn new(limit: u32) -> Self {
        Self {
            limit,
            budget: Default::default(),
        }
    }
    pub fn room() -> Self {
        Self::new(60)
    }
    pub fn available(&self) -> u32 {
        let b = self.budget.lock().expect("budget lock poisoned");
        self.limit - b.spent - b.reserved - b.lent
    }
    pub fn reserve(&self, remote: bool) -> Result<Reservation, ChannelError> {
        let mut b = self.budget.lock().expect("budget lock poisoned");
        let left = self.limit - b.spent - b.reserved - b.lent;
        if left == 0 {
            return Err(err("budget-exhausted", "ask budget exhausted"));
        }
        b.reserved += 1;
        let lent = if remote { (left - 1) / 2 } else { 0 };
        b.lent += lent;
        Ok(Reservation {
            root: self.clone(),
            lent,
            delivered: false,
            used: 0,
        })
    }
}
pub struct Reservation {
    root: AskRoot,
    pub lent: u32,
    delivered: bool,
    used: u32,
}
impl Reservation {
    pub fn deliver(&mut self) {
        if !self.delivered {
            let mut b = self.root.budget.lock().expect("budget lock poisoned");
            b.reserved -= 1;
            b.spent += 1;
            self.delivered = true
        }
    }
    pub fn settle(mut self, used: u32) {
        self.used = used.min(self.lent)
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut b = self.root.budget.lock().expect("budget lock poisoned");
        if !self.delivered {
            b.reserved -= 1
        }
        b.lent -= self.lent;
        b.spent += self.used
    }
}
#[derive(Default)]
struct Inbox {
    waiting: bool,
    queue: VecDeque<String>,
    signal: Arc<Notify>,
    root: AskRoot,
}
struct WaitGuard<'a>(&'a Peers, String, Arc<Notify>);
impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if let Some(box_) = self
            .0
            .inboxes
            .lock()
            .expect("inboxes lock poisoned")
            .get_mut(&self.1)
            .filter(|i| Arc::ptr_eq(&i.signal, &self.2))
        {
            box_.waiting = false
        }
    }
}
struct Ask {
    from: String,
    to: String,
    question: String,
    loan: Reservation,
}
#[derive(Default)]
pub struct Peers {
    inboxes: Mutex<HashMap<String, Inbox>>,
    asks: Mutex<HashMap<String, Ask>>,
}
impl Peers {
    pub fn root(&self, key: &str) -> AskRoot {
        self.inboxes
            .lock()
            .expect("inboxes lock poisoned")
            .entry(key.into())
            .or_default()
            .root
            .clone()
    }
    pub fn reset(&self, key: &str, root: AskRoot) {
        self.inboxes
            .lock()
            .expect("inboxes lock poisoned")
            .entry(key.into())
            .or_default()
            .root = root
    }
    pub fn close(&self, key: &str) {
        self.asks
            .lock()
            .expect("asks lock poisoned")
            .retain(|_, a| a.from != key && a.to != key);
        if let Some(i) = self
            .inboxes
            .lock()
            .expect("inboxes lock poisoned")
            .remove(key)
        {
            i.signal.notify_one()
        }
    }
    pub fn notify(&self, key: &str, text: String) {
        let mut all = self.inboxes.lock().expect("inboxes lock poisoned");
        let i = all.entry(key.into()).or_default();
        i.queue.push_back(text);
        i.signal.notify_one()
    }
    pub async fn wait(&self, key: &str, secs: u64) -> Result<String, ChannelError> {
        let notify = {
            let mut all = self.inboxes.lock().expect("inboxes lock poisoned");
            let i = all.entry(key.into()).or_default();
            if i.waiting {
                return Err(failed("this session is already waiting"));
            }
            i.waiting = true;
            i.signal.clone()
        };
        let _guard = WaitGuard(self, key.into(), notify.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs.min(150));

        loop {
            if let Some(text) = self
                .inboxes
                .lock()
                .expect("inboxes lock poisoned")
                .get_mut(key)
                .filter(|i| Arc::ptr_eq(&i.signal, &notify))
                .ok_or_else(|| failed("session closed"))?
                .queue
                .pop_front()
            {
                return Ok(text);
            }
            tokio::select! {_=notify.notified()=>{},_=tokio::time::sleep_until(deadline)=>return Ok("No answer yet.".into())}
        }
    }
    pub async fn call(
        &self,
        hub: &Hub,
        key: &str,
        tool: &str,
        args: &Value,
    ) -> Result<String, ChannelError> {
        let caller = hub.session(key)?;
        let mut closed = caller.lock().map_err(crate::failed)?.lifetime();
        let origin = closed.clone();
        tokio::select! {biased;
            _=closed.wait_for(|v|*v)=>Err(failed("session ended")),
            result=self.call_live(hub,key,tool,args,caller,origin)=>result
        }
    }
    async fn call_live(
        &self,
        hub: &Hub,
        key: &str,
        tool: &str,
        args: &Value,
        caller: crate::session::Session,
        origin: watch::Receiver<bool>,
    ) -> Result<String, ChannelError> {
        match tool {
            "peers" => {
                let mut live = hub.live();
                let inboxes = self.inboxes.lock().map_err(crate::failed)?;
                for row in live.as_array_mut().expect("live session list") {
                    let key = s(row, "key").to_owned();
                    let waiting = inboxes.get(&key).is_some_and(|i| i.waiting);
                    row["waiting"] = waiting.into();
                }
                drop(inboxes);
                for row in live.as_array_mut().expect("live session list") {
                    if row["waiting"] != true
                        && row["status"] == "running"
                        && let Ok(session) = hub.session(s(row, "key"))
                    {
                        let touched = session.lock().map_err(crate::failed)?.touched;
                        if crate::now().saturating_sub(touched) > 90_000 {
                            row["still"] = touched.into();
                        }
                    }
                }
                Ok(live.to_string())
            }
            "wait" => {
                self.wait(key, args["seconds"].as_u64().unwrap_or(150))
                    .await
            }
            "work" => Ok(hub.rooms.work(hub, key, args).await?.to_string()),
            "read" => {
                let from = s(args, "from");
                if let Some(room) = from.strip_prefix("room/") {
                    return Ok(hub.rooms.view(room)?.to_string());
                }
                if let Some(ask) = self
                    .asks
                    .lock()
                    .map_err(crate::failed)?
                    .get(from)
                    .filter(|a| a.from == key || a.to == key)
                {
                    return Ok(ask.question.clone());
                }
                let actor = hub.session(from)?;
                let actor = actor.lock().map_err(crate::failed)?;
                let count = args["count"].as_u64().unwrap_or(5) as usize;
                let end = actor
                    .log
                    .iter()
                    .position(|e| args.get("before").is_some() && e["id"] == args["before"])
                    .unwrap_or(actor.log.len());
                let messages: Vec<_> = actor.log[..end]
                    .iter()
                    .filter(|e| matches!(s(e, "type"), "assistant.message" | "user.message"))
                    .collect();
                Ok(json!(&messages[messages.len().saturating_sub(count)..]).to_string())
            }
            "send" => {
                let text = s(args, "message");
                if let Some(id) = args["cancel"]
                    .as_str()
                    .or_else(|| args["reply_to"].as_str())
                {
                    let cancel = args.get("cancel").is_some();
                    let mut asks = self.asks.lock().map_err(crate::failed)?;
                    let a = asks.get(id).ok_or_else(|| bad("unknown ask"))?;
                    if (if cancel { &a.from } else { &a.to }) != key {
                        return Err(bad("not your ask"));
                    }
                    let a = asks.remove(id).expect("ask checked under the same lock");
                    drop(asks);
                    a.loan.settle(0);
                    hub.rooms.heard(
                        &a.to,
                        &a.from,
                        if cancel { "silent" } else { "answer" },
                        text,
                        Some(id),
                    );
                    if !cancel {
                        self.notify(&a.from, format!("{id}: {text}"));
                    }
                    return Ok(if cancel { "Cancelled." } else { "Answered." }.into());
                }
                let to = s(args, "to");
                if to.is_empty() || to == key || text.trim().is_empty() {
                    return Err(bad("to and message are required"));
                }
                if let Some(room) = to.strip_prefix("room/") {
                    let (id, seat) = room.split_once('/').unwrap_or((room, ""));
                    hub.rooms.say_as(hub, key, id, seat, text)?;
                    return Ok("Sent.".into());
                }
                let root = self.root(key);
                let expect = args["expect_reply"] != false;
                let mut reservation = if expect {
                    Some(root.reserve(to.contains('@'))?)
                } else {
                    None
                };
                let id = format!("a{}", uid());
                if let Some((address, host)) = to.rsplit_once('@') {
                    let remote = hub
                        .remote
                        .as_ref()
                        .ok_or_else(|| failed("host unreachable"))?;
                    let response=remote.send(host,json!({"from":key,"to":address,"message":text,"ask":id,"budget":reservation.as_ref().map(|r|r.lent)})).await?;
                    if let Some(mut r) = reservation {
                        r.deliver();
                        r.settle(response["used"].as_u64().unwrap_or(0).min(60) as u32)
                    }
                    return Ok(response.to_string());
                }
                let target = if hub.session(to).is_ok() {
                    to.to_owned()
                } else {
                    let cwd = caller.lock().map_err(crate::failed)?.cwd.clone();
                    let (backend, session) = to
                        .split_once('/')
                        .map_or((to, None), |(b, id)| (b, Some(id)));
                    hub.open(json!({"backend":backend,"target":{"kind":if session.is_some(){"resume"}else{"create"},"sessionId":session,"cwd":args.get("folder").cloned().unwrap_or(json!(cwd))}}),true).await?
                };
                let actor = hub.session(&target)?;
                if *origin.borrow() {
                    return Err(failed("caller closed"));
                }
                let message = format!("{key} ({id}): {text}");
                if let Some(mut loan) = reservation.take() {
                    let mut actor = actor.lock().map_err(crate::failed)?;
                    if actor.closed {
                        return Err(failed("session closed"));
                    }
                    let waiting = self
                        .inboxes
                        .lock()
                        .map_err(crate::failed)?
                        .get(&target)
                        .is_some_and(|i| i.waiting);
                    if waiting {
                        self.reset(&target, root);
                        self.notify(&target, message)
                    } else {
                        let receipt=actor.submit_turn(&json!({"placement":"followup","input":{"text":message,"clientMessageId":id}}), None,root)?;
                        if receipt["accepted"] != true {
                            return Err(failed(receipt));
                        }
                    }
                    loan.deliver();
                    self.asks.lock().map_err(crate::failed)?.insert(
                        id.clone(),
                        Ask {
                            from: key.into(),
                            to: target.clone(),
                            question: text.into(),
                            loan,
                        },
                    );
                } else {
                    self.notify(&target, message)
                }
                hub.rooms.heard(
                    key,
                    &target,
                    if expect { "ask" } else { "note" },
                    text,
                    expect.then_some(id.as_str()),
                );
                Ok(id)
            }
            _ => Err(bad("unknown tool")),
        }
    }
}
#[async_trait::async_trait]
pub trait Remote: Send + Sync {
    async fn send(&self, host: &str, message: Value) -> Reply;
}
type Entries = Arc<Mutex<HashMap<String, (String, watch::Sender<bool>)>>>;
#[derive(Clone)]
struct ServerState {
    hub: Weak<Inner>,
    entries: Entries,
}
pub struct PeerServer {
    url: String,
    entries: Entries,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for PeerServer {
    fn drop(&mut self) {
        self.task.abort()
    }
}
pub struct Loan {
    pub config: PathBuf,
    token: String,
    entries: Entries,
}
impl Loan {
    pub fn bind(&self, key: &str) {
        self.entries
            .lock()
            .expect("entries lock poisoned")
            .get_mut(&self.token)
            .expect("outstanding peer loan")
            .0 = key.into()
    }
}
impl Drop for Loan {
    fn drop(&mut self) {
        self.entries
            .lock()
            .expect("entries lock poisoned")
            .remove(&self.token);
        if let Err(e) = std::fs::remove_file(&self.config) {
            eprintln!("release peer config: {e}")
        }
    }
}
impl PeerServer {
    pub async fn start(hub: &Hub) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let entries = Entries::default();
        let router = server_router(ServerState {
            entries: entries.clone(),
            hub: Arc::downgrade(&hub.0),
        });
        let task = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                eprintln!("peer server: {e}")
            }
        });
        Ok(Self { url, entries, task })
    }
    pub(crate) fn revoke(&self, key: &str) {
        self.entries
            .lock()
            .expect("entries lock poisoned")
            .retain(|_, (owner, _)| owner != key)
    }
    pub fn lend(&self, dir: &Path) -> std::io::Result<Loan> {
        std::fs::create_dir_all(dir)?;
        let config = dir.join(format!("{}.json", uid()));
        let token = uid();
        save(
            &config,
            json!({"url":self.url,"token":token}).to_string().as_bytes(),
        )?;
        self.entries
            .lock()
            .expect("entries lock poisoned")
            .insert(token.clone(), (String::new(), watch::channel(false).0));
        Ok(Loan {
            entries: self.entries.clone(),
            token,
            config,
        })
    }
}
async fn handle(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Body,
) -> (StatusCode, Json<Value>) {
    let fail = |status, message: String| (status, Json(json!({"error":message})));
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let caller = state
        .entries
        .lock()
        .expect("entries lock poisoned")
        .iter()
        .find(|(t, _)| bool::from(t.as_bytes().ct_eq(token.as_bytes())))
        .map(|(_, (key, lifetime))| (key.clone(), lifetime.subscribe()));
    let Some((key, mut lifetime)) = caller.filter(|c| !c.0.is_empty()) else {
        return fail(StatusCode::NOT_FOUND, "not found".into());
    };
    let Ok(bytes) = to_bytes(body, 512 * 1024).await else {
        return fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the message is too long".into(),
        );
    };
    let m: Value = match serde_json::from_slice(&bytes) {
        Ok(m) => m,
        Err(e) => return fail(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let Some(hub) = state.hub.upgrade().map(Hub) else {
        return fail(StatusCode::GONE, "host stopped".into());
    };
    tokio::select! {biased;_=lifetime.changed()=>fail(StatusCode::BAD_REQUEST,"session ended".into()),result=hub.peers.call(&hub,&key,s(&m,"tool"),&m["args"])=>match result{Ok(text)=>(StatusCode::OK,Json(json!({"text":text}))),Err(e)=>fail(StatusCode::BAD_REQUEST,e.message)}}
}

fn server_router(state: ServerState) -> Router {
    Router::new().route("/", post(handle)).with_state(state)
}

#[cfg(test)]
mod wait_tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_wait_is_rejected_without_replacing_first_waiter() {
        let peers = Peers::default();
        let mut first = Box::pin(peers.wait("session", 30));
        tokio::select! {
            biased;
            result = &mut first => panic!("first waiter unexpectedly finished: {result:?}"),
            _ = tokio::task::yield_now() => (),
        }

        let second = peers.wait("session", 30).await;
        assert!(second.is_err());
        peers.notify("session", "answer".into());
        assert_eq!(
            first.await.expect("first waiter should receive its answer"),
            "answer"
        );
    }
}
