use crate::{
    AgentOp, Reply, bad,
    drivers::{AgentDriver, Control},
    err, failed,
    files::Files,
    now, s, uid,
};
use dsh_types::{InstanceId, TurnToken};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{mpsc, oneshot, watch};
pub type Session = Arc<Mutex<SessionActor>>;
pub type Stream = mpsc::UnboundedReceiver<Value>;
pub struct Attachment {
    pub high_water: u64,
    pub snapshot: Value,
    pub events: Stream,
}
struct Submission {
    fingerprint: Value,
    receipt: Value,
    reply: Reply,
    delivery: Option<watch::Sender<Option<Reply>>>,
}
pub(crate) enum RoomReply {
    Text(String),
    DeadSession(InstanceId, TurnToken),
}
pub(crate) struct RoomTurn {
    pub room: String,
    pub fence: crate::rooms::TurnFence,
    pub reply: tokio::sync::oneshot::Sender<RoomReply>,
}
struct Pending {
    root: crate::peers::AskRoot,
    room: Option<RoomTurn>,
    input: Value,
    images: Vec<Value>,
}
struct Running {
    room: Option<RoomTurn>,
    input_id: String,
    token: TurnToken,
    control: mpsc::UnboundedSender<Control>,
    text: String,
    index: u64,
    cancel: Option<watch::Sender<Value>>,
    cause: String,
}
struct Job {
    input: Value,
    token: TurnToken,
    rx: mpsc::UnboundedReceiver<Control>,
}
pub struct SessionActor {
    pub(crate) hub: Weak<crate::hub::Inner>,
    pub key: String,
    pub instance: InstanceId,
    pub backend: String,
    pub session_id: String,
    pub cwd: PathBuf,
    pub(crate) files: Files,
    pub log: Vec<Value>,
    pub closed: bool,
    lifetime: watch::Sender<bool>,
    pub touched: u64,
    pub settings: Value,
    pub(crate) codex: Option<crate::drivers::codex::Controls>,
    state: Option<Running>,
    number: u64,
    queue: VecDeque<Pending>,
    submissions: BTreeMap<String, Submission>,
    listeners: Vec<mpsc::UnboundedSender<Value>>,
    driver: Option<mpsc::UnboundedSender<Job>>,
    pub(crate) shutdown: Option<oneshot::Receiver<std::io::Result<()>>>,
    stop: Option<oneshot::Sender<()>>,
    pending: BTreeMap<String, crate::asks::Prompt>,
    settled: HashMap<String, Value>,
    tasks: HashMap<String, Value>,
}
impl SessionActor {
    pub fn start(
        instance: InstanceId,
        backend: String,
        cwd: PathBuf,
        mut driver: Box<dyn AgentDriver>,
        settings: Value,
    ) -> Session {
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        let (done, shutdown) = oneshot::channel();
        let (stop, mut stopping) = oneshot::channel();
        let session_id = driver.id().to_owned();
        let key = format!("{backend}/{session_id}");
        let actor = Arc::new(Mutex::new(Self {
            hub: Weak::new(),
            key,
            instance,
            backend,
            cwd,
            session_id,
            files: Files::default(),
            log: vec![],
            closed: false,
            lifetime: watch::channel(false).0,
            touched: now(),
            settings,
            codex: driver.codex_controls(),
            state: None,
            number: 0,
            queue: VecDeque::new(),
            submissions: BTreeMap::new(),
            listeners: vec![],
            driver: Some(tx),
            shutdown: Some(shutdown),
            stop: Some(stop),
            pending: BTreeMap::new(),
            settled: HashMap::new(),
            tasks: HashMap::new(),
        }));
        let weak = Arc::downgrade(&actor);
        tokio::spawn(async move {
            'jobs: while let Some(mut job) = rx.recv().await {
                let (events, mut stream) = mpsc::unbounded_channel();
                let run = driver.turn(job.input, &mut job.rx, &events);
                tokio::pin!(run);
                let result = loop {
                    tokio::select! {
                        biased;
                        _ = &mut stopping => break 'jobs,
                        res=&mut run=>break res,
                        Some(event)=stream.recv()=>Self::deliver(&weak,job.token,event),
                    }
                };
                while let Ok(e) = stream.try_recv() {
                    Self::deliver(&weak, job.token, e)
                }
                if let Some(actor) = weak.upgrade() {
                    let mut a = actor.lock().expect("actor lock poisoned");
                    if !a.closed {
                        a.finish(job.token, result)
                    }
                }
            }
            let result = driver.shutdown().await;
            drop(driver);
            if let Err(e) = &result {
                eprintln!("driver shutdown: {e}");
            }
            let _ = done.send(result);
        });
        actor
    }
    fn deliver(weak: &Weak<Mutex<Self>>, token: TurnToken, e: Value) {
        if let Some(actor) = weak.upgrade() {
            actor.lock().expect("actor lock poisoned").event(token, e)
        }
    }
    pub(crate) fn seed(&mut self, mut snapshot: Value) {
        if let Value::Array(log) = snapshot["events"].take() {
            self.number = log
                .iter()
                .filter_map(|e| e["turn"].as_u64())
                .max()
                .unwrap_or(0);
            self.log = log;
        }
        for k in ["title", "model"] {
            if let Some(v) = snapshot.get(k) {
                self.settings[k] = v.clone()
            }
        }
    }
    pub fn active(&self) -> Value {
        self.state
            .as_ref()
            .map(|r| json!({"turn":r.token.0,"turnToken":r.token}))
            .unwrap_or(Value::Null)
    }
    pub(crate) fn last_turn(&self) -> (InstanceId, TurnToken) {
        (self.instance, TurnToken(self.number))
    }
    pub fn idle(&self) -> bool {
        self.state.is_none()
    }
    pub fn detached(&self) -> bool {
        self.listeners.iter().all(|l| l.is_closed())
    }
    pub fn describe(&self) -> Value {
        let mut d = json!({"key":self.key,"backendId":self.backend,"sessionId":self.session_id,"instanceId":self.instance.0.to_string(),"activeTurn":self.active(),"cost":null,"cwd":self.cwd,"status":if self.idle(){"idle"}else if !self.pending.is_empty(){"requires-action"}else{"running"}});
        let asks: Vec<_> = self.pending.values().filter_map(|a| a.shown()).collect();
        if !asks.is_empty() {
            d["asks"] = asks.into()
        }
        for key in ["model", "title"] {
            if let Some(v) = self.settings.get(key) {
                d[key] = v.clone()
            }
        }
        d
    }
    pub fn snapshot(&self, feed: Option<&str>) -> Value {
        let mut view = self.describe();
        view["submissions"] = Value::Array(
            self.submissions
                .values()
                .map(|s| s.receipt.clone())
                .collect(),
        );
        view["capabilities"] = self.capabilities();
        if let Some(node) = feed {
            view["feed"] = format!("{node}/s/{}", self.key).into()
        } else {
            view["events"] = Value::Array(self.log.clone())
        }
        view
    }
    pub fn attach(&mut self) -> Attachment {
        let (tx, events) = mpsc::unbounded_channel();
        self.listeners.retain(|l| !l.is_closed());
        self.listeners.push(tx);
        self.touched = now();
        Attachment {
            high_water: self.log.len() as u64,
            snapshot: self.snapshot(None),
            events,
        }
    }
    fn broadcast(&mut self, msg: Value) {
        self.listeners.retain(|tx| tx.send(msg.clone()).is_ok())
    }
    fn publish(&mut self, mut e: Value) {
        self.touched = now();
        e["time"] = self.touched.into();
        self.log.push(e.clone());
        if matches!(
            s(&e, "type"),
            "permission.request"
                | "question.request"
                | "permission.settled"
                | "question.settled"
                | "turn.start"
                | "turn.end"
                | "host.state"
        ) && let Some(hub) = self.hub.upgrade()
        {
            hub.rooms.sessions_changed();
        }
        self.broadcast(json!({"op":"events","key":self.key,"instanceId":self.instance.0.to_string(),"activeTurn":self.active(),"cost":null,"events":[e]}))
    }
    pub(crate) fn lifetime(&self) -> watch::Receiver<bool> {
        self.lifetime.subscribe()
    }
    pub fn close(&mut self) {
        self.lifetime.send_replace(true);
        self.closed = true;
        self.stop.take();
        self.driver.take();
        self.codex.take();
        if let Some(r) = self.state.take() {
            if let Some(tx) = r.cancel {
                let mut result = tx.borrow().clone();
                result["outcome"] = "skipped".into();
                result["reason"] = "target-no-longer-active".into();
                tx.send_replace(result);
            }
            self.resolve_delivery(
                &r.input_id,
                Err(err("submission-unknown", "session closed during submit")),
            );
            let _ = r.control.send(Control::Stop);
        }
        self.broadcast(json!({"op":"closed","key":self.key}));
        self.listeners.clear();
        self.queue.clear()
    }
    fn queued(&mut self) {
        self.publish(json!({"type":"pending.changed","items":self.queue.iter().map(|p|json!({"id":p.input["clientMessageId"],"text":p.input["text"],"placement":"followup"})).collect::<Vec<_>>()}))
    }
    pub(crate) fn halt_room(
        &mut self,
        id: &str,
        invalid: impl Fn(&crate::rooms::TurnFence) -> bool,
    ) {
        let stale = |turn: &RoomTurn| turn.room == id && invalid(&turn.fence);
        let size = self.queue.len();
        self.queue.retain(|p| !p.room.as_ref().is_some_and(stale));
        if self.queue.len() != size {
            self.queued();
        }
        if let Some(r) = &self.state
            && r.room.as_ref().is_some_and(stale)
            && r.cancel.is_none()
        {
            let target = json!({"instanceId":self.instance.0.to_string(),"turnToken":r.token});
            if let Err(e) = self.cancel(&json!({"target":target})) {
                eprintln!("halt room: {e}")
            }
        }
    }
    pub fn submit(&mut self, m: &Value) -> Reply {
        self.submit_turn(m, None, Default::default())
    }
    pub(crate) fn submit_turn(
        &mut self,
        m: &Value,
        room: Option<RoomTurn>,
        root: crate::peers::AskRoot,
    ) -> Reply {
        if self
            .hub
            .upgrade()
            .is_some_and(|hub| hub.draining.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(err("disposed", "host is restarting"));
        }
        let input = &m["input"];
        let id = s(input, "clientMessageId");
        let placement = match s(m, "placement") {
            p @ ("followup" | "steer" | "now") => p,
            _ => "turn",
        };
        let fingerprint = json!([placement, input["text"], input["images"]]);
        if let Some(previous) = self.submissions.get(id) {
            return if previous.fingerprint == fingerprint {
                previous.reply.clone()
            } else {
                Err(err(
                    "input-id-conflict",
                    "clientMessageId already belongs to a different input",
                ))
            };
        }
        let images = if let Some(v) = input.get("images") {
            self.files.stage(v)?
        } else {
            vec![]
        };
        let receipt = json!({"type":"input.delivery","clientMessageId":id,"placement":placement,"state":"received","time":now()});
        self.publish(receipt.clone());
        let pending = Pending {
            root,
            room,
            input: input.clone(),
            images,
        };
        let reply = if self.state.as_ref().is_some_and(|r| r.cancel.is_some())
            || self.queue.len() >= 20
        {
            Ok(
                json!({"accepted":false,"dropped":true,"reason":if self.queue.len()>=20{"too many messages are already waiting for this turn"}else{"a cancellation is still unsettled for this session"}}),
            )
        } else if self.idle() {
            self.begin(pending)
        } else {
            self.queue.push_back(pending);
            self.queued();
            Ok(json!({"accepted":true}))
        };
        let awaiting = self.state.as_ref().is_some_and(|r| r.input_id == id);
        self.submissions.insert(
            id.into(),
            Submission {
                fingerprint,
                receipt,
                reply: reply.clone(),
                delivery: awaiting.then(|| watch::channel(None).0),
            },
        );
        if !awaiting {
            self.resolve_delivery(id, reply.clone())
        }
        reply
    }
    pub(crate) fn delivery(&self, id: &str) -> Option<watch::Receiver<Option<Reply>>> {
        self.submissions
            .get(id)?
            .delivery
            .as_ref()
            .map(watch::Sender::subscribe)
    }
    fn resolve_delivery(&mut self, id: &str, reply: Reply) {
        let Some(sub) = self.submissions.get_mut(id) else {
            return;
        };
        if sub.receipt["state"] != "received" {
            return;
        }
        sub.reply = reply.clone();
        let receipt = &mut sub.receipt;
        receipt["time"] = now().into();
        match &reply {
            Ok(r) => {
                receipt["state"] = if r["accepted"] == true {
                    "accepted"
                } else {
                    "refused"
                }
                .into();
                receipt["result"] = r.clone()
            }
            Err(e) => {
                receipt["state"] = "unknown".into();
                receipt["error"] = json!(e)
            }
        }
        if let Some(delivery) = sub.delivery.take() {
            delivery.send_replace(Some(reply));
        }
        let event = receipt.clone();
        self.publish(event);
    }
    fn begin(&mut self, mut p: Pending) -> Reply {
        if *self.lifetime.borrow() {
            self.lifetime = watch::channel(false).0;
        }
        self.number += 1;
        let token = TurnToken(self.number);
        let (control, rx) = mpsc::unbounded_channel();
        let id = s(&p.input, "clientMessageId").to_owned();
        let mut user = json!({"type":"user.message","id":id,"anchor":id,"clientMessageId":id,"seq":self.log.len()+1,"source":"user","turn":token,"text":p.input["text"],"blocks":[{"type":"text","text":p.input["text"]}]});
        if !p.images.is_empty() {
            user["images"] = p.images.into()
        }
        for k in ["model", "effort", "mode"] {
            p.input[k] = self.settings[k].clone()
        }
        self.driver
            .as_ref()
            .ok_or_else(|| err("not-live", "session closed"))?
            .send(Job {
                token,
                input: p.input,
                rx,
            })
            .map_err(|e| err("submission-unknown", e))?;
        // A queued peer request must not lend its root to the turn ahead of it.
        if let Some(hub) = self.hub.upgrade() {
            hub.peers.reset(&self.key, p.root);
        }
        self.state = Some(Running {
            room: p.room,
            input_id: id,
            token,
            control,
            text: String::new(),
            index: 0,
            cancel: None,
            cause: String::new(),
        });
        self.publish(json!({"type":"turn.start","turn":token,"origin":"user"}));
        self.publish(user);
        Ok(json!({"accepted":true}))
    }
    pub fn event(&mut self, token: TurnToken, mut e: Value) {
        let Some(r) = self.state.as_mut().filter(|r| r.token == token) else {
            return;
        };
        if e["type"] == "driver.accepted" {
            let id = r.input_id.clone();
            self.resolve_delivery(&id, Ok(json!({"accepted":true})));
            return;
        }
        e["turn"] = json!(token);
        match s(&e, "type") {
            "assistant.delta" => {
                if e["delta"]["kind"] == "text" {
                    r.text += s(&e["delta"], "text")
                }
                e["attemptId"] = token.0.to_string().into();
                e["index"] = r.index.into();
                r.index += 1
            }
            "permission.request" | "question.request" => {
                let id = s(&e["request"], "requestId");
                let kind = if e["type"] == "permission.request" {
                    "permission"
                } else {
                    "question"
                };
                self.settled.remove(id);
                self.pending.insert(
                    id.to_owned(),
                    crate::asks::Prompt::new(kind, e["request"].clone()),
                );
            }
            "tool.call" | "tool.output" | "tool.result" => {
                self.tasks.insert(s(&e, "callId").into(), e.clone());
            }
            "turn.end" => return self.finish(token, Ok(e["outcome"].clone())),
            _ => {}
        }
        self.publish(e)
    }
    fn finish(&mut self, token: TurnToken, result: Reply) {
        if self.state.as_ref().is_none_or(|r| r.token != token) {
            return;
        }
        let r = self.state.take().expect("matching active turn");
        let delivery = match &result {
            Ok(_) => Ok(json!({"accepted":true})),
            Err(e) => Err(err("submission-unknown", &e.message)),
        };
        self.resolve_delivery(&r.input_id, delivery);
        self.pending.clear();
        if !r.text.is_empty() {
            self.publish(json!({"type":"assistant.message","seq":self.log.len()+1,"turn":token,"step":1,"attemptId":token.0.to_string(),"anchor":token.0.to_string(),"blocks":[{"type":"text","text":r.text}],"canonical":true}))
        }
        let dead = result.as_ref().is_err_and(|e| e.code == "dead-session")
            && r.cancel.is_none()
            && r.text.is_empty();
        let outcome = match result {
            Ok(v) => v,
            Err(e) => {
                self.publish(json!({"type":"error","message":e.message}));
                "failed".into()
            }
        };
        self.publish(json!({"type":"turn.end","turn":token,"outcome":outcome}));
        if let Some(turn) = r.room {
            if dead {
                let _ = turn
                    .reply
                    .send(RoomReply::DeadSession(self.instance, token));
            } else if outcome == "completed" && !r.text.trim().is_empty() {
                let _ = turn.reply.send(RoomReply::Text(r.text));
            }
        }
        if let Some(tx) = r.cancel {
            let mut receipt = tx.borrow().clone();
            receipt["outcome"] = if outcome == "cancelled" || outcome == "interrupted" {
                "confirmed"
            } else {
                "unknown"
            }
            .into();
            receipt["stillQueued"] = Value::Array(
                self.queue
                    .iter()
                    .map(|p| p.input["clientMessageId"].clone())
                    .collect(),
            );
            self.cancel_receipt(&receipt);
            tx.send_replace(receipt);
        }
        if let Some(next) = self.queue.pop_front() {
            self.queued();
            if let Err(e) = self.begin(next) {
                self.publish(json!({"type":"error","message":e.message}))
            }
        }
    }
    fn cancel_receipt(&mut self, v: &Value) {
        let mut event = v.clone();
        event["type"] = "turn.cancel.receipt".into();
        self.publish(event)
    }
    pub fn cancel(&mut self, m: &Value) -> Result<watch::Receiver<Value>, crate::ChannelError> {
        let target = &m["target"];
        if target.is_null() && !self.idle() {
            return Err(err(
                "cancel-target-required",
                "cancel needs the instanceId and turnToken of the turn it stops",
            ));
        }
        let cause = if m["cause"] == "interrupt" {
            "interrupt"
        } else {
            "user"
        };
        let current = s(target, "instanceId") == self.instance.0.to_string()
            && self
                .state
                .as_ref()
                .is_some_and(|r| target["turnToken"] == r.token.0);
        if current
            && let Some(r) = &self.state
            && let Some(tx) = &r.cancel
        {
            return if r.cause == cause {
                Ok(tx.subscribe())
            } else {
                Err(err(
                    "cancel-conflict",
                    "this turn is already being cancelled with another cause",
                ))
            };
        }
        let id = uid();
        let mut receipt = json!({"cancelId":id,"target":target});
        self.publish(
            json!({"type":"turn.cancel.request","cancelId":id,"target":target,"cause":cause}),
        );
        if !current {
            receipt["outcome"] = "skipped".into();
            receipt["reason"] = "target-no-longer-active".into();
            self.cancel_receipt(&receipt);
            return Ok(watch::channel(receipt).1);
        }
        self.lifetime.send_replace(true);
        if cause == "interrupt" {
            self.queue.clear();
            self.queued()
        }
        let (tx, rx) = watch::channel(receipt);
        let r = self.state.as_mut().expect("active turn");
        r.cause = cause.into();
        r.cancel = Some(tx);
        r.control.send(Control::Cancel).map_err(failed)?;
        Ok(rx)
    }
    fn answer(&mut self, id: &str, decision: Value, kind: &str) -> Reply {
        if let Some(winner) = self.settled.get(id) {
            return Ok(json!({"already":winner}));
        }
        if !self.pending.get(id).is_some_and(|k| k.kind == kind) {
            return Ok(json!({}));
        }
        self.pending.remove(id);
        let r = self.state.as_ref().expect("active turn");
        r.control
            .send(Control::Answer(id.into(), decision.clone()))
            .map_err(failed)?;
        let outcome = decision.get("kind").cloned().unwrap_or(decision);
        self.settled.insert(id.into(), outcome.clone());
        self.publish(json!({"type":format!("{kind}.settled"),"requestId":id,"outcome":outcome}));
        Ok(json!({}))
    }
    fn capabilities(&self) -> Value {
        let mock = self.backend == "mock";
        let codex = self.codex.is_some();
        json!({
            "permissions":true,"questions":mock,"compact":mock||codex,"init":mock,
            "context":mock,"tasks":mock,"account":mock||codex,"fork":false,"rewind":false,
            "goals":mock||codex,"subagents":mock,"rename":true,"subagentHistory":mock,
            "mcpReconnect":mock||codex,"mcpToggle":mock,"queues":true,
            "images":{"maxImagesPerMessage":8,"maxImageBytes":2097152,"maxMessageImageBytes":2097152,"mediaTypes":["image/png","image/gif","image/jpeg","image/webp"]},
            "models":{"current":self.settings["model"],"options":[]},
            "modes": if codex { json!({"current":self.settings["mode"],"options":[
                {"id":"read-only","label":"Read only"},{"id":"auto","label":"Auto"},{"id":"full-access","label":"Full access"}]}) }
                else { json!({"current":self.settings.get("mode").cloned().unwrap_or("default".into()),
                "options":[{"id":"default","label":"Default"},{"id":"bypassPermissions","label":"Bypass permissions"}]}) },
            "effort":{"current":self.settings["effort"],"levels":[{"id":"low"},{"id":"medium"},{"id":"high"}]},
            "commands":[],"auth":null
        })
    }
    pub fn command(&mut self, op: AgentOp, m: &Value) -> Reply {
        use AgentOp::*;
        if self.closed {
            return Err(err(
                "not-live",
                "this session is no longer running on the host",
            ));
        }
        self.touched = now();
        match op {
            Capabilities => Ok(self.capabilities()),
            Handoff => Ok(crate::handoff::packet(self)),
            Submit => self.submit(m),
            Submission => Ok(self
                .submissions
                .get(s(m, "clientMessageId"))
                .map(|sub| sub.receipt.clone())
                .unwrap_or(Value::Null)),
            Permission => self.answer(s(m, "requestId"), m["decision"].clone(), "permission"),
            Question => self.answer(s(m, "requestId"), m["answers"].clone(), "question"),
            AskAnswer => {
                let Some((id, prompt, view)) = self.pending.iter_mut().find_map(|(id, p)| {
                    let view = p.shown()?;
                    (view["id"] == m["ask"]).then_some((id.clone(), p, view))
                }) else {
                    return Ok(json!({"already":true}));
                };
                let kind = prompt.kind;
                if let Some(answer) = prompt.take(&view, m)? {
                    self.answer(&id, answer, kind)?;
                } else if let Some(hub) = self.hub.upgrade() {
                    hub.rooms.sessions_changed();
                }
                Ok(json!({}))
            }
            Model | Effort | Mode | Rename => {
                let k = if op == Rename { "title" } else { op.as_str() };
                self.settings[k] = m[k].clone();
                self.publish(json!({"type":"host.state",(k):m[k]}));
                Ok(if op == Effort || op == Rename {
                    json!({})
                } else {
                    json!({(k):m[k]})
                })
            }
            Inventory => Ok(self.files.inventory(&self.cwd)),
            InstructionFile | InstructionFileSave => self.files.instruction(
                &self.cwd,
                s(m, "path"),
                (op == InstructionFileSave).then(|| s(m, "text")),
            ),
            PutFile => self.files.put(&self.cwd, m),
            Commands => Ok(json!({"commands":self.capabilities()["commands"]})),
            _ if self.backend != "mock"
                && !(self.codex.is_some() && matches!(op, Goal | Compact | McpReconnect)) =>
            {
                Err(err(
                    "unsupported",
                    format!("this session has no {}", op.as_str()),
                ))
            }
            Context => Ok(
                json!({"used":self.log.iter().skip(self.settings["contextStart"].as_u64().unwrap_or(0) as usize).map(|e|s(e,"text").chars().count()).sum::<usize>(),"max":100000,"categories":[]}),
            ),
            Account => Ok(json!({"provider":"mock"})),
            Auth => Ok(json!({"auth":"ready","login":false})),
            Goal => {
                if m["action"] == "set" {
                    self.settings["goal"] = json!({"id":uid(),"objective":m["objective"],"tokenBudget":m["tokenBudget"]})
                }
                if m["action"] == "clear" {
                    self.settings["goal"] = Value::Null
                } else {
                    self.settings["goal"]["phase"] = if m["action"] == "pause" {
                        "paused"
                    } else {
                        "active"
                    }
                    .into()
                }
                self.publish(json!({"type":"goal.change","operation":m["action"],"goal":self.settings["goal"]}));
                Ok(json!({}))
            }
            TaskOutput => Ok(json!({"text":self.tasks.get(s(m,"taskId")).map(|t|&t["text"])})),
            TaskStop | SubagentStop => Ok(
                json!({"stopped":self.tasks.remove(s(m,if op==TaskStop{"taskId"}else{"agentId"})).is_some()}),
            ),
            SubagentHistory => Ok(
                json!({"events":self.log.iter().filter(|e|e["agentId"]==m["agentId"]).collect::<Vec<_>>(),"hasEarlier":false}),
            ),
            McpToggle | McpReconnect => {
                self.settings["mcp"][s(m, "server")] =
                    m.get("enabled").cloned().unwrap_or(true.into());
                Ok(json!({}))
            }
            Init | Compact => {
                if op == Compact {
                    self.settings["contextStart"] = self.log.len().into();
                }
                self.publish(json!({"type":format!("session.{}",op.as_str())}));
                Ok(json!({}))
            }
            _ => Err(bad("not a session operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FailingDriver;
    #[async_trait::async_trait]
    impl AgentDriver for FailingDriver {
        fn id(&self) -> &str {
            "test"
        }
        async fn turn(
            &mut self,
            _: Value,
            _: &mut crate::drivers::Input,
            _: &crate::drivers::Events,
        ) -> Reply {
            std::future::pending().await
        }
        async fn shutdown(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("job termination failed"))
        }
    }
    #[tokio::test]
    async fn blocked_turn_close_reports_driver_failure() -> Result<(), Box<dyn std::error::Error>> {
        let actor = SessionActor::start(
            InstanceId(1),
            "test".into(),
            PathBuf::new(),
            Box::new(FailingDriver),
            json!({}),
        );
        actor
            .lock()
            .map_err(|_| "actor")?
            .submit(&json!({"input":{"text":"test","clientMessageId":"busy"}}))?;
        tokio::task::yield_now().await;
        let done = {
            let mut actor = actor.lock().map_err(|_| "actor")?;
            actor.close();
            actor.shutdown.take().ok_or("missing receipt")?
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), done).await??;
        assert_eq!(
            result.err().map(|e| e.to_string()).as_deref(),
            Some("job termination failed")
        );
        Ok(())
    }
}
