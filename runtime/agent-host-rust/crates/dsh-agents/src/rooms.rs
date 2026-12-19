#[path = "room_delivery.rs"]
mod delivery;
#[path = "room_feed.rs"]
mod feed;
#[path = "room_membership.rs"]
mod membership;
use crate::{AgentOp, ChannelError, Reply, bad, err, failed, hub::Hub, now, s, uid};
use base64::{Engine, engine::general_purpose::STANDARD};
use dsh_protocol::room_log::Record;
use dsh_types::HaltGeneration;
use dsh_types::HiveHostId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokio::sync::watch;
#[derive(Clone, Serialize, Deserialize)]
struct Room {
    host: HiveHostId,
    records: Vec<Record>,
    id: String,
    title: String,
    cwd: PathBuf,
    seats: BTreeMap<String, Value>,
    messages: Vec<Value>,
    tasks: BTreeMap<String, Value>,
    halt: HaltGeneration,
    paused: bool,
    archived: bool,
    files: BTreeMap<String, Value>,
    #[serde(skip)]
    actors: BTreeMap<String, std::sync::Weak<Mutex<crate::session::SessionActor>>>,
    #[serde(skip)]
    budget: crate::peers::AskRoot,
    #[serde(skip)]
    admission: std::sync::Arc<tokio::sync::Mutex<()>>,
    #[serde(skip)]
    opening: std::sync::Arc<tokio::sync::Mutex<()>>,
    #[serde(skip)]
    invalidate: std::sync::Arc<tokio::sync::Notify>,
}
#[derive(Clone, Debug)]
pub(crate) struct TurnFence {
    generation: HaltGeneration,
    control: Option<String>,
    binding: Option<(String, Option<String>)>,
}
#[derive(Clone, Debug)]
pub struct TaskRevisionFence {
    room: String,
    task: String,
    revision: u64,
    turn: TurnFence,
    owner: String,
}
#[derive(Clone)]
pub struct Wake {
    room: String,
    seat: String,
    fence: TurnFence,
    text: String,
}
pub struct RoomsCoordinator {
    pub host: HiveHostId,
    changed: watch::Sender<u64>,
    talk: Mutex<Vec<Value>>,
    rooms: Mutex<BTreeMap<String, Room>>,
    file: PathBuf,
    store: Option<dsh_storage::CoreStore>,
}
fn codex_seat(agent: &str) -> bool {
    agent == "codex" || agent.starts_with("codex/")
}
impl Room {
    fn pause(&mut self) {
        self.halt.0 += 1;
        self.paused = true;
    }
    fn turn_fence(&self) -> TurnFence {
        TurnFence {
            generation: self.halt,
            binding: None,
            control: self
                .records
                .iter()
                .rev()
                .find(|r| r.body.get("paused").is_some_and(Value::is_boolean))
                .map(|r| r.id.clone()),
        }
    }
    fn check(&self, fence: &TurnFence) -> bool {
        if self.paused
            || self.archived
            || fence.binding.as_ref().is_some_and(|(id, reset)| {
                !self.seats.contains_key(id) || self.reset_id(id) != *reset
            })
        {
            return false;
        }
        if self.halt == fence.generation {
            return true;
        }
        // Control records survive chat compaction and are sorted by room_log::before.
        // A late pause only invalidates turns whose observed control precedes it.
        for r in self.records.iter().rev() {
            if Some(&r.id) == fence.control.as_ref() {
                return true;
            }
            if r.body.get("paused") == Some(&Value::Bool(true)) {
                return false;
            }
        }
        false
    }
    fn member(&self, key: &str) -> Option<String> {
        self.find_seat(key).or_else(|| {
            self.seats
                .iter()
                .find(|(_, row)| row["key"] == key || row["agent"] == key)
                .map(|(id, _)| id.clone())
        })
    }
    fn view(&self) -> Value {
        let mut view = json!(self);
        view.as_object_mut()
            .expect("serialized room")
            .remove("files");
        view.as_object_mut()
            .expect("serialized room")
            .remove("records");
        view
    }
    fn add(&mut self, title: &str, to: &str, details: &Value) -> Result<String, ChannelError> {
        let seat = if to.is_empty() {
            None
        } else {
            Some(self.member(to).ok_or_else(|| bad("unknown seat"))?)
        };
        let mut index = self.tasks.len() + 1;
        while self.tasks.contains_key(&format!("t{index}")) {
            index += 1;
        }
        let id = format!("t{index}");
        self.tasks.insert(id.clone(),json!({"id":id,"title":title.trim(),"details":details["details"],"needs":details["needs"],"steps":details["steps"],"for":seat,"state":"free","revision":1}));
        Ok(id)
    }
    fn revise(&mut self, id: &str) -> Result<&mut Value, ChannelError> {
        let t = self.tasks.get_mut(id).ok_or_else(|| bad("unknown task"))?;
        t["revision"] = (t["revision"].as_u64().expect("task revision") + 1).into();
        Ok(t)
    }
    fn wake(&self, seat: &str, text: &str) -> Wake {
        Wake {
            room: self.id.clone(),
            seat: seat.into(),
            fence: self.seat_fence(seat),
            text: text.into(),
        }
    }
}
fn dead_session(error: &ChannelError) -> bool {
    error.code == "not-found"
        || error
            .message
            .to_ascii_lowercase()
            .split_once("session")
            .is_some_and(|(_, v)| v.contains("not found"))
}
fn missing() -> ChannelError {
    err("not-found", "no such room")
}
impl RoomsCoordinator {
    pub fn new(root: &Path) -> std::io::Result<Self> {
        Self::with_host(root, feed::load_host(root)?)
    }
    pub(crate) fn with_host(root: &Path, host: HiveHostId) -> std::io::Result<Self> {
        let file = root.join("rooms.json");
        let mut rooms: BTreeMap<String, Room> = if file.try_exists()? {
            serde_json::from_slice(&std::fs::read(&file)?)?
        } else {
            BTreeMap::new()
        };
        for room in rooms.values_mut() {
            room.compact_chat();
            room.budget = crate::peers::AskRoot::room();
            for seat in room.seats.values_mut() {
                seat["key"] = Value::Null
            }
        }
        let path = root.join("talk.json");
        let talk = if path.try_exists()? {
            serde_json::from_slice(&std::fs::read(path)?)?
        } else {
            vec![]
        };
        Ok(Self {
            talk: Mutex::new(talk),
            host,
            changed: watch::channel(0).0,
            rooms: Mutex::new(rooms),
            file,
            store: None,
        })
    }
    fn edit<T>(
        &self,
        change: impl FnOnce(&mut BTreeMap<String, Room>) -> Result<T, ChannelError>,
    ) -> Result<T, ChannelError> {
        let mut guard = self.rooms.lock().map_err(crate::failed)?;
        let mut draft = guard.clone();
        let result = change(&mut draft)?;
        for (id, room) in draft.iter_mut() {
            room.updates(guard.get(id));
        }
        self.commit_rooms(&mut guard, draft)?;
        Ok(result)
    }
    fn commit_rooms(
        &self,
        guard: &mut BTreeMap<String, Room>,
        draft: BTreeMap<String, Room>,
    ) -> Result<(), ChannelError> {
        self.persist(guard, &draft)?;
        for (id, old) in guard.iter() {
            let current = draft.get(id);
            if current.is_none_or(|new| {
                new.halt != old.halt
                    || new.seats != old.seats
                    || new.records.len() != old.records.len()
                        && old
                            .seats
                            .keys()
                            .any(|id| old.reset_id(id) != new.reset_id(id))
            }) {
                old.invalidate.notify_waiters();
                for actor in old.actors.values().filter_map(|a| a.upgrade()) {
                    actor
                        .lock()
                        .map_err(crate::failed)?
                        .halt_room(id, |fence| current.is_none_or(|room| !room.check(fence)));
                }
            }
        }
        *guard = draft;
        self.changed.send_modify(|n| *n += 1);
        Ok(())
    }
    pub(crate) fn sessions_changed(&self) {
        self.changed.send_modify(|n| *n += 1);
    }
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
    pub fn feed(&self, hub: &Hub, name: &str) -> Option<Vec<Value>> {
        if name == "talk" {
            return Some(self.talk.lock().expect("talk lock poisoned").clone());
        }
        if name == "hive" {
            let mut rows: Vec<_> = self
                .rooms
                .lock()
                .expect("rooms lock poisoned")
                .values()
                .filter(|r| r.deleted() || !r.archived)
                .map(|r| {
                    if r.deleted() {
                        json!({"room":r.id,"deleted":true})
                    } else {
                        json!({"room":r.id,"title":r.title,"cwd":r.cwd,"nodes":[self.host]})
                    }
                })
                .collect();
            let mut sessions = hub.live();
            for session in sessions.as_array_mut().expect("live session list") {
                session["agent"] = session["backendId"].clone();
                session["busy"] = (session["status"] != "idle").into()
            }
            let agents = hub
                .catalog
                .lock()
                .expect("catalog lock poisoned")
                .list(&json!({"only":[]}))
                .ok()?;
            rows.push(json!({"here":{"id":self.host,"name":format!("device {}",self.host.0),"sessions":sessions,"agents":agents}}));
            return Some(rows);
        }
        let id = name.strip_prefix("t/")?;
        let rooms = self.rooms.lock().expect("rooms lock poisoned");
        Some(rooms.get(id)?.records.iter().map(|r| json!(r)).collect())
    }
    pub fn list(&self) -> Value {
        Value::Array(
            self.rooms
                .lock()
                .expect("rooms lock poisoned")
                .values()
                .filter(|r| !r.deleted())
                .map(Room::view)
                .collect(),
        )
    }
    pub fn view(&self, id: &str) -> Reply {
        self.rooms
            .lock()
            .map_err(crate::failed)?
            .get(id)
            .filter(|r| !r.deleted())
            .map(Room::view)
            .ok_or_else(missing)
    }
    pub fn manage(&self, id: &str, action: &str) -> Reply {
        self.edit(|rooms| {
            let r = rooms.get_mut(id).ok_or_else(missing)?;
            if r.deleted() && action != "delete" {
                return Err(missing());
            }
            match action {
                "resume" => {
                    r.paused = false;
                    r.archived = false
                }
                "archive" | "pause" => {
                    r.pause();
                    r.archived = action == "archive"
                }
                "delete" => {
                    r.delete();
                }
                _ => return Err(bad("unknown room action")),
            }
            Ok(json!({}))
        })
    }
    pub(crate) async fn seat_mode(&self, hub: &Hub, m: &Value) -> Reply {
        let id = s(m, "room");
        let serial = self
            .rooms
            .lock()
            .map_err(crate::failed)?
            .get(id)
            .ok_or_else(missing)?
            .opening
            .clone();
        let _guard = serial.lock().await;
        let (seat, key, agent) = {
            let rooms = self.rooms.lock().map_err(crate::failed)?;
            let room = rooms.get(id).ok_or_else(missing)?;
            let seat = room
                .member(s(m, "seat"))
                .ok_or_else(|| bad("unknown seat"))?;
            let key = room.seats[&seat]["key"].as_str().map(str::to_owned);
            let agent = s(&room.seats[&seat], "agent").to_owned();
            (seat, key, agent)
        };
        let mode = s(m, "mode");
        let mode = if codex_seat(&agent) {
            crate::drivers::codex::mode_id(mode)?
        } else {
            mode
        };
        let mode = Self::apply_seat_mode(hub, key.as_deref(), &json!({"mode":mode})).await?;
        self.edit(|rooms| {
            let room = rooms.get_mut(id).ok_or_else(missing)?;
            room.seats
                .get_mut(&seat)
                .ok_or_else(|| bad("unknown seat"))?["mode"] = mode;
            Ok(json!({}))
        })
    }
    async fn apply_seat_mode(
        hub: &Hub,
        key: Option<&str>,
        request: &Value,
    ) -> Result<Value, ChannelError> {
        if let Some(key) = key
            && hub.session(key).is_ok()
        {
            return Ok(hub.set_mode(key, request).await?["mode"].clone());
        }
        Ok(request["mode"].clone())
    }
    pub fn command(&self, hub: &Hub, op: AgentOp, m: &Value) -> Reply {
        self.route(hub, op, m, None)
    }
    pub(crate) fn say_as(&self, hub: &Hub, key: &str, id: &str, seat: &str, text: &str) -> Reply {
        self.route(
            hub,
            AgentOp::RoomSay,
            &json!({"room":id,"text":text,"to":seat}),
            Some(key),
        )
    }
    fn route(&self, hub: &Hub, op: AgentOp, m: &Value, sender: Option<&str>) -> Reply {
        use AgentOp::*;
        let id = s(m, "room");
        let text = s(m, "text");
        let mut wakes = vec![];
        let attachments = if op == RoomSay {
            crate::commands::room_files(m)?
        } else {
            vec![]
        };

        if op == RoomFile {
            return self
                .rooms
                .lock()
                .map_err(crate::failed)?
                .get(id)
                .and_then(|r| r.files.get(s(m, "file")))
                .cloned()
                .ok_or_else(|| err("not-found", "no such file"));
        }
        if op == RoomMade {
            let rooms = self.rooms.lock().map_err(crate::failed)?;
            let r = rooms.get(id).ok_or_else(missing)?;
            let path = s(m, "path");
            if !r
                .tasks
                .get(s(m, "task"))
                .is_some_and(|t| t["made"].as_array().is_some_and(|a| a.contains(&m["path"])))
            {
                return Err(err("not-found", "file was not made by this task"));
            }
            let path = local(&r.cwd, path)?;
            let bytes = std::fs::read(&path)?;
            return Ok(
                json!({"name":path.file_name().expect("validated room filename").to_string_lossy(),"size":bytes.len(),"mediaType":"application/octet-stream","data":STANDARD.encode(bytes)}),
            );
        }
        let change = |rooms: &mut BTreeMap<String, Room>| {
            if op == RoomOpen {
                let id = HiveHostId::mint().map_err(failed)?.0;
                let mut r = Room {
                    host: self.host.clone(),
                    records: vec![],
                    id: id.clone(),
                    title: m["title"]
                        .as_str()
                        .unwrap_or_else(|| text.lines().next().unwrap_or_default())
                        .into(),
                    cwd: crate::commands::folder(m)?,
                    seats: BTreeMap::new(),
                    tasks: BTreeMap::new(),
                    messages: vec![json!({"from":"you","text":text,"time":now()})],
                    halt: HaltGeneration(0),
                    paused: false,
                    archived: false,
                    files: BTreeMap::new(),
                    actors: Default::default(),
                    budget: crate::peers::AskRoot::room(),
                    admission: Default::default(),
                    opening: Default::default(),
                    invalidate: Default::default(),
                };
                if m["each"] == true {
                    r.append(json!({"open":{"title":r.title,"cwd":r.cwd,"each":true}}));
                }
                let agents = m["agents"]
                    .as_array()
                    .ok_or_else(|| bad("agents required"))?;
                if agents.is_empty() {
                    return Err(failed("pick agents that can be reached"));
                }
                for (n, a) in agents.iter().enumerate() {
                    let name = a
                        .as_str()
                        .ok_or_else(|| bad("agent name must be a string"))?;
                    let mut seat = name.to_owned();
                    if r.seats.contains_key(name) {
                        seat = format!("{name}-{}", n + 1)
                    }
                    let bound = hub.session(name).ok().map(|_| name);
                    if bound.is_none() {
                        hub.spec(name, r.cwd.clone(), None)?;
                    }
                    r.seats.insert(
                        seat.clone(),
                        json!({"id":seat,"agent":bound.and_then(|k|k.split_once('/')).map_or(name,|v|v.0),"node":self.host,"mode":m["modes"][name],"key":bound}),
                    );
                    if m["each"] == true {
                        let task = r.add(name, &seat, m)?;
                        r.tasks.get_mut(&task).expect("newly added task")["state"] = "doing".into();
                        r.tasks.get_mut(&task).expect("newly added task")["who"] =
                            seat.clone().into()
                    }
                    if m["each"] == true || m["first"].as_array().is_some_and(|f| f.contains(a)) {
                        wakes.push(r.wake(&seat, text))
                    }
                }
                if wakes.is_empty() {
                    wakes.push(r.wake(agents[0].as_str().expect("agent seat name"), text))
                }
                rooms.insert(id.clone(), r);
                return Ok(json!({"room":id}));
            }
            let r = rooms.get_mut(id).ok_or_else(missing)?;
            if r.deleted() {
                return Err(missing());
            }
            let to = s(m, "to");
            let task = s(m, "task");
            let from = if let Some(key) = sender {
                if r.paused || r.archived {
                    return Err(failed("room paused"));
                }
                r.seats
                    .iter()
                    .find(|(_, v)| v["key"] == key)
                    .map(|(seat, _)| seat.clone())
                    .ok_or_else(|| bad("not a room member"))?
            } else {
                "you".to_string()
            };
            match op {
                RoomStop | RoomSay
                    if op == RoomStop
                        || sender.is_none()
                            && matches!(text.trim(), "全部停下" | "全部停止" | "stop all") =>
                {
                    r.pause();
                }
                RoomSay => {
                    if sender.is_none() {
                        r.budget = crate::peers::AskRoot::room();
                        r.paused = false;
                    }
                    let mut files = vec![];
                    for file in attachments {
                        let id = uid();
                        files.push(json!({"id":id,"size":file["size"],"name":file["name"],"mediaType":file["mediaType"]}));
                        r.files.insert(id, file);
                    }
                    r.messages
                        .push(json!({"from":from,"text":text,"to":to,"files":files,"time":now()}));
                    let targets = r.recipients(to, text, &from)?;
                    wakes.extend(targets.iter().map(|id| r.wake(id, text)));
                }
                RoomAdd => {
                    r.add(s(m, "title"), to, m)?;
                    if let Some(seat) = r.member(to) {
                        wakes.push(r.wake(&seat, s(m, "title")))
                    }
                }
                RoomAssign => {
                    let seat = r.member(to).ok_or_else(|| bad("unknown seat"))?;
                    let t = r.revise(task)?;
                    t["for"] = seat.clone().into();
                    t["who"] = Value::Null;
                    t["state"] = "free".into();
                    wakes.push(r.wake(&seat, task))
                }
                RoomAnswer => {
                    let t = r.revise(task)?;
                    t["answer"] = text.into();
                    t["state"] = "doing".into();
                    let who = s(t, "who").to_owned();
                    if !who.is_empty() {
                        wakes.push(r.wake(&who, text))
                    }
                }
                _ => return Err(bad("unknown room operation")),
            }
            Ok(json!({}))
        };
        let result = self.edit(change)?;
        for wake in wakes {
            let activity = hub.activity()?;
            let hub = hub.clone();
            tokio::spawn(async move {
                let _activity = activity;
                if let Err(e) = Self::deliver(&hub, wake).await {
                    eprintln!("room wake: {e}")
                }
            });
        }
        Ok(result)
    }
    pub fn fence(&self, room: &str, task: &str) -> Result<TaskRevisionFence, ChannelError> {
        let rooms = self.rooms.lock().map_err(crate::failed)?;
        let r = rooms.get(room).ok_or_else(missing)?;
        let t = r.tasks.get(task).ok_or_else(|| bad("unknown task"))?;
        Ok(TaskRevisionFence {
            room: room.into(),
            task: task.into(),
            turn: r.seat_fence(s(t, "who")),
            revision: t["revision"].as_u64().expect("task revision"),
            owner: s(t, "who").into(),
        })
    }
    pub async fn finish(
        &self,
        f: TaskRevisionFence,
        done: &str,
        paths: Vec<String>,
    ) -> Result<bool, ChannelError> {
        let cwd = self
            .rooms
            .lock()
            .map_err(crate::failed)?
            .get(&f.room)
            .ok_or_else(missing)?
            .cwd
            .clone();
        if paths.len() > 12 {
            return Err(bad("at most 12 files"));
        }
        let checked = tokio::task::spawn_blocking(move || {
            for p in &paths {
                local(&cwd, p)?;
            }
            Ok::<_, ChannelError>(paths)
        })
        .await
        .map_err(failed)?;
        self.edit(|rooms| {
            let Some(r) = rooms.get_mut(&f.room).filter(|r| r.check(&f.turn)) else {
                return Ok(false);
            };
            let Some(t) = r.tasks.get_mut(&f.task).filter(|t| {
                t["revision"] == f.revision && t["who"] == f.owner && t["state"] == "doing"
            }) else {
                return Ok(false);
            };
            t["state"] = "done".into();
            t["done"] = done.into();
            t["made"] = json!(checked?);
            t["revision"] = (f.revision + 1).into();
            Ok(true)
        })
    }
    pub async fn work(&self, hub: &Hub, key: &str, m: &Value) -> Reply {
        let mut id = s(m, "room").trim_start_matches("room/").to_owned();
        if let Some(with) = m["with"].as_array() {
            let mut agents = vec![json!(key)];
            agents.extend(with.clone());
            let cwd = hub.session(key)?.lock().map_err(crate::failed)?.cwd.clone();
            id = s(
                &self.command(
                    hub,
                    AgentOp::RoomOpen,
                    &json!({"agents":agents,"text":m["title"],"title":m["title"],"cwd":cwd}),
                )?,
                "room",
            )
            .into()
        }
        if id.is_empty() {
            return Ok(Value::Array(
                self.rooms
                    .lock()
                    .map_err(crate::failed)?
                    .values()
                    .filter(|r| r.member(key).is_some())
                    .map(Room::view)
                    .collect(),
            ));
        }
        let fence = self.edit(|rooms| {
            let r = rooms.get_mut(&id).ok_or_else(missing)?;
            if r.paused || r.archived {
                return Err(failed("room paused"));
            }
            let who = r.member(key).ok_or_else(|| bad("not a room member"))?;
            for add in m["add"].as_array().into_iter().flatten() {
                r.add(s(add, "title"), s(add, "for"), add)?;
            }
            if let Some(t) = m["take"].as_str() {
                let row = r.tasks.get(t).ok_or_else(|| bad("unknown task"))?;
                if row["state"] != "free"
                    || !row["for"].is_null() && row["for"] != who
                    || row["needs"].as_array().is_some_and(|needs| {
                        needs.iter().any(|n| {
                            !r.tasks.values().any(|d| {
                                (&d["id"] == n || &d["title"] == n) && d["state"] == "done"
                            })
                        })
                    })
                {
                    return Err(bad("task is unavailable"));
                }
                let row = r.revise(t)?;
                row["who"] = who.clone().into();
                row["state"] = "doing".into()
            }
            let task = r
                .tasks
                .values()
                .find(|t| t["who"] == who && t["state"] == "doing")
                .map(|t| s(t, "id").to_owned());
            if let Some(id) = &task
                && ["step", "ask", "options", "drop"]
                    .iter()
                    .any(|k| m.get(k).is_some())
            {
                let t = r.revise(id)?;
                for k in ["step", "ask", "options", "drop"] {
                    if let Some(v) = m.get(k) {
                        t[k] = v.clone()
                    }
                }
                if m.get("drop").is_some() {
                    t["state"] = "free".into();
                    t["who"] = Value::Null
                } else if m.get("ask").is_some() {
                    t["state"] = "waiting".into()
                }
            }
            Ok(task.map(|task| TaskRevisionFence {
                turn: r.seat_fence(&who),
                revision: r.tasks[&task]["revision"].as_u64().expect("task revision"),
                owner: who,
                task,
                room: id.clone(),
            }))
        })?;
        if let Some(done) = m["done"].as_str() {
            let fence = fence.ok_or_else(|| bad("no task"))?;
            if !self
                .finish(
                    fence,
                    done,
                    serde_json::from_value(m.get("made").cloned().unwrap_or(json!([])))
                        .map_err(bad)?,
                )
                .await?
            {
                return Ok(Value::Null);
            }
        }
        self.view(&id)
    }
}
fn local(cwd: &Path, p: &str) -> Result<PathBuf, ChannelError> {
    let target = cwd.join(p).canonicalize()?;
    if !target.starts_with(cwd.canonicalize()?) || !target.is_file() {
        return Err(bad("not a workspace file"));
    }
    Ok(target)
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    fn remote(at: u64, body: Value) -> Record {
        Record {
            id: format!("remote-{at}"),
            at: (at, HiveHostId("remote".into())),
            time: at,
            body: body.as_object().unwrap().clone(),
        }
    }

    async fn event(events: &mut crate::session::Stream, kind: &str) -> Value {
        while let Some(frame) = events.recv().await {
            if frame["events"][0]["type"] == kind {
                return frame["events"][0].clone();
            }
        }
        panic!("session ended before {kind}")
    }

    async fn resumed_room(
        root: &Path,
    ) -> Result<(Hub, TaskRevisionFence, Record), Box<dyn std::error::Error>> {
        let hub = Hub::simulation(root)?;
        hub.rooms
            .merge_records(
                &hub,
                "r",
                vec![
                    remote(1, json!({"open":{"title":"room","cwd":root}})),
                    remote(2, json!({"seat":{"id":"a","agent":"mock"}})),
                    remote(3, json!({"seat":{"id":"b","agent":"mock"}})),
                ],
            )
            .await?;
        hub.rooms
            .work(
                &hub,
                "a",
                &json!({"room":"r","add":[{"title":"old"}],"take":"t1"}),
            )
            .await?;
        let old = hub.rooms.fence("r", "t1")?;
        let mut pause = remote(20, json!({"paused":true}));
        let mut resume = remote(20, json!({"paused":false}));
        // Tied clocks: UTF-16 orders the surrogate pair before U+E000, unlike UTF-8.
        pause.id = "\u{1f600}".into();
        resume.id = "\u{e000}".into();
        hub.rooms.merge_records(&hub, "r", vec![resume]).await?;
        Ok((hub, old, pause))
    }

    #[tokio::test]
    async fn late_pause_rejects_pre_pause_fence_without_repausing()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (hub, old, pause) = resumed_room(root.path()).await?;
        let fresh = hub.rooms.fence("r", "t1")?;
        hub.rooms.merge_records(&hub, "r", vec![pause]).await?;
        assert!(!hub.rooms.finish(old, "stale", vec![]).await?);
        let room = hub.rooms.view("r")?;
        assert_eq!(room["paused"], false);
        assert_eq!(room["tasks"]["t1"]["state"], "doing");
        assert!(hub.rooms.finish(fresh, "fresh", vec![]).await?);
        Ok(())
    }

    #[tokio::test]
    async fn late_pause_counts_once_and_preserves_new_claim()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (hub, _, pause) = resumed_room(root.path()).await?;
        hub.rooms
            .work(
                &hub,
                "b",
                &json!({"room":"r","add":[{"title":"new"}],"take":"t2"}),
            )
            .await?;
        let fresh = hub.rooms.fence("r", "t2")?;
        hub.rooms
            .merge_records(&hub, "r", vec![pause.clone(), pause.clone()])
            .await?;
        assert_eq!(hub.rooms.view("r")?["halt"], 1);
        let changes = hub.rooms.changes();
        hub.rooms.merge_records(&hub, "r", vec![pause]).await?;
        assert!(!changes.has_changed()?);
        assert_eq!(hub.rooms.view("r")?["halt"], 1);
        assert!(hub.rooms.finish(fresh, "fresh", vec![]).await?);
        assert_eq!(hub.rooms.view("r")?["tasks"]["t2"]["state"], "done");
        Ok(())
    }

    #[tokio::test]
    async fn late_pause_preserves_fresh_slot_waiter_until_next_pause()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (hub, _, pause) = resumed_room(root.path()).await?;
        hub.slots.resize(0);
        let wake = hub.rooms.rooms.lock().unwrap()["r"].wake("b", "fresh");
        let mut blocked = std::pin::pin!(RoomsCoordinator::deliver(&hub, wake));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        hub.rooms.merge_records(&hub, "r", vec![pause]).await?;
        assert!(futures_util::poll!(&mut blocked).is_pending());
        hub.rooms
            .merge_records(&hub, "r", vec![remote(21, json!({"paused":true}))])
            .await?;
        assert!(matches!(
            futures_util::poll!(&mut blocked),
            std::task::Poll::Ready(Ok(()))
        ));
        assert!(hub.rooms.view("r")?["seats"]["b"]["key"].is_null());
        Ok(())
    }

    #[tokio::test]
    async fn late_pause_cancels_only_old_turns_and_allows_fresh_replies()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::time::{Duration, timeout};
        let root = tempfile::tempdir()?;
        let hub = Hub::simulation(root.path())?;
        let open = || {
            hub.open(
                json!({"backend":"mock","target":{"kind":"create","cwd":root.path()}}),
                false,
            )
        };
        let a = open().await?;
        let b = open().await?;
        let mut old = hub.session(&a)?.lock().unwrap().attach().events;
        let mut fresh = hub.session(&b)?.lock().unwrap().attach().events;
        let opened = hub.execute(&json!({"op":"room-open","text":"!hang","agents":[a,b],"first":[a],"cwd":root.path()})).await?;
        let id = opened["room"].as_str().ok_or("room")?;
        let limit = Duration::from_secs(2);
        timeout(limit, event(&mut old, "turn.start")).await?;
        let wake = |seat: &str, text: &str| hub.rooms.rooms.lock().unwrap()[id].wake(seat, text);
        RoomsCoordinator::deliver(&hub, wake(&a, "stale queued")).await?;
        hub.rooms
            .merge_records(&hub, id, vec![remote(22, json!({"paused":false}))])
            .await?;
        RoomsCoordinator::deliver(&hub, wake(&a, "fresh queued")).await?;
        RoomsCoordinator::deliver(&hub, wake(&b, "!question")).await?;
        let question = timeout(limit, event(&mut fresh, "question.request")).await?;
        let mut changes = hub.rooms.changes();
        hub.rooms
            .merge_records(&hub, id, vec![remote(21, json!({"paused":true}))])
            .await?;
        assert_eq!(
            timeout(limit, event(&mut old, "turn.end")).await?["outcome"],
            "cancelled"
        );
        hub.execute(&json!({"op":"question","key":b,"requestId":question["request"]["requestId"],"answers":{"answers":[]}})).await?;
        assert_eq!(
            timeout(limit, event(&mut fresh, "turn.end")).await?["outcome"],
            "completed"
        );
        timeout(limit, async {
            loop {
                changes.changed().await?;
                let room = hub.rooms.view(id)?;
                let messages = room["messages"].as_array().ok_or("messages")?;
                assert!(!messages.iter().any(|m| m["text"] == "stale queued"));
                if messages.iter().any(|m| m["text"] == "fresh queued")
                    && messages.iter().any(|m| m["text"] == "!question")
                {
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
            }
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn remote_pause_cancels_running_and_waiting_turns_across_resume()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::time::{Duration, timeout};
        let root = tempfile::tempdir()?;
        let hub = Hub::simulation(root.path())?;
        hub.slots.resize(1);
        let key = hub
            .open(
                json!({"backend":"mock","target":{"kind":"create","cwd":root.path()}}),
                false,
            )
            .await?;
        let actor = hub.session(&key)?;
        let mut events = actor.lock().unwrap().attach().events;
        let opened = hub.execute(&json!({"op":"room-open","text":"!hang","agents":[key],"each":true,"cwd":root.path()})).await?;
        let id = opened["room"].as_str().ok_or("room")?;
        let limit = Duration::from_secs(2);
        timeout(limit, event(&mut events, "turn.start")).await?;
        hub.rooms
            .merge_records(
                &hub,
                id,
                vec![remote(20, json!({"seat":{"id":"cold","agent":"mock"}}))],
            )
            .await?;
        let fence = hub.rooms.fence(id, "t1")?;
        let wake = hub.rooms.rooms.lock().unwrap()[id].wake("cold", "stale");
        let mut blocked = std::pin::pin!(RoomsCoordinator::deliver(&hub, wake));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        let pause = remote(21, json!({"paused":true}));
        timeout(
            limit,
            hub.rooms.merge_records(&hub, id, vec![pause.clone()]),
        )
        .await??;
        assert_eq!(hub.rooms.view(id)?["paused"], true);
        let resume = remote(22, json!({"paused":false}));
        hub.rooms
            .merge_records(&hub, id, vec![resume.clone()])
            .await?;
        assert_eq!(hub.rooms.view(id)?["paused"], false);
        timeout(limit, blocked).await??;
        assert_eq!(
            timeout(limit, event(&mut events, "turn.end")).await?["outcome"],
            "cancelled"
        );
        let current = hub.rooms.fence(id, "t1")?;
        assert_eq!(current.revision, fence.revision);
        assert_eq!(current.owner, fence.owner);
        assert_eq!(current.turn.generation.0, fence.turn.generation.0 + 1);
        assert!(!hub.rooms.finish(fence, "stale", vec![]).await?);
        assert_eq!(hub.rooms.view(id)?["tasks"]["t1"]["state"], "doing");
        assert!(hub.rooms.view(id)?["seats"]["cold"]["key"].is_null());
        assert_eq!(
            hub.rooms.view(id)?["messages"]
                .as_array()
                .ok_or("messages")?
                .len(),
            1
        );
        hub.rooms
            .merge_records(&hub, id, vec![pause, resume])
            .await?;
        assert_eq!(
            hub.rooms.fence(id, "t1")?.turn.generation,
            current.turn.generation
        );
        hub.rooms
            .merge_records(
                &hub,
                id,
                vec![
                    remote(24, json!({"paused":false})),
                    remote(23, json!({"paused":true})),
                ],
            )
            .await?;
        assert_eq!(hub.rooms.view(id)?["paused"], false);
        assert!(!hub.rooms.finish(current, "stale again", vec![]).await?);
        assert!(
            hub.rooms
                .finish(hub.rooms.fence(id, "t1")?, "fresh", vec![])
                .await?
        );
        Ok(())
    }

    #[test]
    fn unreadable_room_snapshot_is_not_an_empty_room_set() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("rooms.json"))?;
        let result = RoomsCoordinator::with_host(root.path(), HiveHostId("fixture".into()));
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn room_persist_failure_does_not_commit_or_notify() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let rooms = RoomsCoordinator::with_host(root.path(), HiveHostId("fixture".into()))?;
        std::fs::create_dir(rooms.file.clone())?;
        let mut changed = rooms.changes();
        let result = rooms.edit(|_| Ok(()));
        assert!(result.is_err());
        assert!(rooms.rooms.lock().unwrap().is_empty());
        assert_eq!(*changed.borrow_and_update(), 0);
        Ok(())
    }
}

#[cfg(test)]
mod v212_membership_tests {
    use super::*;

    fn remote(at: u64, body: Value) -> Record {
        Record {
            id: format!("v212-{at}"),
            at: (at, HiveHostId("remote".into())),
            time: at,
            body: body.as_object().cloned().unwrap_or_default(),
        }
    }

    async fn fixture(root: &Path) -> Result<(Hub, Vec<Record>), Box<dyn std::error::Error>> {
        let hub = Hub::simulation(root)?;
        let records = vec![
            remote(1, json!({"open":{"title":"room","cwd":root,"each":false}})),
            remote(
                2,
                json!({"seat":{"id":"seat-a","agent":"mock","mode":"default"}}),
            ),
        ];
        hub.rooms
            .merge_records(&hub, "room", records.clone())
            .await?;
        Ok((hub, records))
    }

    #[tokio::test]
    async fn seat_rename_rebind_remove_and_lost_session_heal()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (hub, _) = fixture(root.path()).await?;
        hub.rooms.edit(|rooms| {
            let room = rooms.get_mut("room").ok_or_else(missing)?;
            room.tasks.insert(
                "t1".into(),
                json!({"id":"t1","who":"seat-a","state":"doing","revision":1}),
            );
            Ok(())
        })?;

        hub.execute(
            &json!({"op":"room-seat-rename","room":"room","seat":"seat-a","name":"Builder"}),
        )
        .await?;
        assert_eq!(
            hub.rooms.view("room")?["seats"]["seat-a"]["name"],
            "Builder"
        );
        hub.execute(&json!({"op":"room-seat-rebind","room":"room","seat":"Builder","agent":"mock","session":"mock/missing-session","cwd":root.path(),"mode":"safe"})).await?;
        let seat = &hub.rooms.view("room")?["seats"]["seat-a"];
        assert_eq!(seat["key"], Value::Null);
        assert_eq!(seat["handle"], "mock/missing-session");
        assert_eq!(seat["mode"], "safe");
        assert_eq!(hub.rooms.forget_session("mock/missing-session")?, 1);
        assert_eq!(
            hub.rooms.view("room")?["seats"]["seat-a"]["handle"],
            Value::Null
        );

        hub.execute(&json!({"op":"room-seat-remove","room":"room","seat":"seat-a"}))
            .await?;
        let room = hub.rooms.view("room")?;
        assert!(room["seats"]["seat-a"].is_null());
        assert_eq!(room["tasks"]["t1"]["state"], "free");
        assert_eq!(room["tasks"]["t1"]["who"], Value::Null);
        Ok(())
    }

    #[tokio::test]
    async fn room_tombstone_persists_and_ignores_replayed_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let (hub, old_records) = fixture(root.path()).await?;
        hub.execute(&json!({"op":"room-delete","room":"room"}))
            .await?;
        assert!(hub.rooms.view("room").is_err());
        assert!(hub.rooms.feed(&hub, "hive").is_some_and(|rows| {
            rows.iter()
                .any(|row| row["room"] == "room" && row["deleted"] == true)
        }));
        let before = hub.rooms.rooms.lock().unwrap()["room"]
            .records
            .iter()
            .map(|record| json!(record))
            .collect::<Vec<_>>();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0]["deleted"], true);

        let restored = RoomsCoordinator::new(root.path())?;
        assert!(restored.view("room").is_err());
        restored.merge_records(&hub, "room", old_records).await?;
        assert!(restored.view("room").is_err());
        let after = restored.rooms.lock().unwrap()["room"]
            .records
            .iter()
            .map(|record| json!(record))
            .collect::<Vec<_>>();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["deleted"], true);
        Ok(())
    }
}
#[cfg(test)]
#[path = "room_delivery_tests.rs"]
mod delivery_tests;
