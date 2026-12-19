use dsh_types::{HiveHostId, Patch, cmp_utf16_code_units};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

// Keep unknown fields (including file references and future record kinds) on the log.
pub const CHAT_HISTORY_LIMIT: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub at: (u64, HiveHostId),
    pub time: u64,
    #[serde(flatten)]
    pub body: Map<String, Value>,
}
impl Record {
    pub fn is_chat(&self) -> bool {
        self.body.contains_key("say")
    }
    pub fn plain_chat(&self) -> bool {
        self.is_chat()
            && !self
                .body
                .get("files")
                .and_then(Value::as_array)
                .is_some_and(|v| !v.is_empty())
            && ![
                "start",
                "about",
                "add",
                "task",
                "on",
                "open",
                "seat",
                "seatMode",
                "paused",
                "seatRemove",
                "seatRebind",
                "deleted",
                "change",
            ]
            .iter()
            .any(|k| self.body.contains_key(*k))
    }
}
pub fn before(a: &Record, b: &Record) -> Ordering {
    a.at.0
        .cmp(&b.at.0)
        .then_with(|| cmp_utf16_code_units(&a.id, &b.id))
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskChange {
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    pub who: Patch<String>,
    #[serde(default, skip_serializing_if = "Patch::is_missing")]
    pub state: Patch<String>,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl TaskChange {
    fn apply(self, task: &mut Value, time: u64) {
        if matches!(&self.state,Patch::Value(s) if s=="doing") && !self.who.is_missing() {
            task["since"] = time.into();
        }
        task.as_object_mut()
            .expect("task object")
            .extend(self.fields);
        match self.who {
            Patch::Missing => (),
            Patch::Null => task["who"] = Value::Null,
            Patch::Value(w) => task["who"] = w.into(),
        }
        match self.state {
            Patch::Value(s) if matches!(s.as_str(), "doing" | "done" | "open" | "need") => {
                task["state"] = s.into()
            }
            Patch::Null => task["state"] = Value::Null,
            _ => (),
        }
    }
}
pub trait RoomLog {
    fn draft(&self, body: Map<String, Value>) -> Record;
    fn know(&mut self, record: Record) -> bool;
    fn all(&self) -> Vec<&Record>;
    fn board(&self) -> Vec<Value>;
}

pub struct Room {
    node: HiveHostId,
    clock: u64,
    records: HashMap<String, Record>,
    floors: HashMap<HiveHostId, u64>,
}
impl Room {
    pub fn new(node: HiveHostId) -> Self {
        Self {
            node,
            clock: 0,
            records: HashMap::new(),
            floors: HashMap::new(),
        }
    }
    pub fn clock(&self) -> u64 {
        self.clock
    }
    pub fn about(&self) -> Option<&Value> {
        self.all()
            .into_iter()
            .find_map(|r| r.body.get("open").filter(|v| v.is_object()))
    }
    pub fn paused(&self) -> bool {
        self.all()
            .into_iter()
            .rev()
            .find_map(|r| r.body.get("paused"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
    pub fn deleted(&self) -> bool {
        self.records
            .values()
            .any(|r| r.body.get("deleted") == Some(&Value::Bool(true)))
    }
    pub fn seats(&self) -> Vec<Value> {
        let mut seats = IndexMap::new();
        let all = self.all();
        let removed: std::collections::HashSet<_> = all
            .iter()
            .filter_map(|r| {
                let v = r.body.get("seatRemove")?;
                v.as_str().or_else(|| v["seat"].as_str())
            })
            .collect();
        for r in all {
            if let Some(seat) = r.body.get("seat")
                && let Some(id) = seat["id"].as_str().filter(|s| !s.is_empty())
            {
                if !removed.contains(id) {
                    seats.entry(id).or_insert_with(|| seat.clone());
                }
            } else if let Some(update) = r.body.get("seatMode").or_else(|| r.body.get("seatRebind"))
                && let Some(id) = update["seat"].as_str()
                && let Some(seat) = seats.get_mut(id)
            {
                for field in ["mode", "name", "cwd", "agent", "node", "label"] {
                    if field != "mode" && r.body.contains_key("seatMode") {
                        break;
                    }
                    if let Some(value) = update[field].as_str()
                        && (!value.is_empty() || matches!(field, "name" | "cwd"))
                    {
                        seat[field] = value.into();
                    }
                }
            }
        }
        seats.into_values().collect()
    }
    pub fn ready(&self) -> Vec<Value> {
        let board = self.board();
        let done: HashSet<_> = board
            .iter()
            .filter(|t| t["state"] == "done")
            .map(|t| &t["id"])
            .collect();
        board
            .iter()
            .filter(|t| {
                t["state"] == "open"
                    && t["needs"]
                        .as_array()
                        .is_some_and(|deps| deps.iter().all(|id| done.contains(id)))
            })
            .cloned()
            .collect()
    }
    /// Only plain messages rotate. File references and room events are permanent.
    pub fn compact(&mut self, keep: usize) {
        let retired: Vec<_> = self
            .all()
            .into_iter()
            .rev()
            .filter(|r| r.plain_chat())
            .skip(keep)
            .map(|r| r.id.clone())
            .collect();
        for id in retired {
            if let Some(record) = self.records.remove(&id) {
                self.floors
                    .entry(record.at.1)
                    .and_modify(|floor| *floor = (*floor).max(record.at.0))
                    .or_insert(record.at.0);
            }
        }
    }
}
impl RoomLog for Room {
    fn draft(&self, body: Map<String, Value>) -> Record {
        let at = (self.clock + 1, self.node.clone());
        let mut suffix = HiveHostId::mint().expect("OS randomness").0;
        suffix.truncate(4);
        Record {
            id: format!("{}.{}.{}", at.0, at.1.0, suffix),
            at,
            time: crate::now_ms(),
            body,
        }
    }
    fn know(&mut self, record: Record) -> bool {
        if (record.plain_chat()
            && self
                .floors
                .get(&record.at.1)
                .is_some_and(|floor| record.at.0 <= *floor))
            || self.records.contains_key(&record.id)
        {
            return false;
        }
        self.clock = self.clock.max(record.at.0);
        self.records.insert(record.id.clone(), record);
        true
    }
    fn all(&self) -> Vec<&Record> {
        let mut all: Vec<_> = self.records.values().collect();
        all.sort_unstable_by(|a, b| before(a, b));
        all
    }
    fn board(&self) -> Vec<Value> {
        let mut adds = IndexMap::new();
        let mut children: HashMap<&str, Vec<&Record>> = HashMap::new();
        for r in self.all() {
            if let Some(id) = r.body.get("add").and_then(|v| v["id"].as_str()) {
                adds.entry(id).or_insert(r);
            }
            if let Some(parent) = r.body.get("on").and_then(Value::as_str) {
                children.entry(parent).or_default().push(r);
            }
        }
        adds.values().map(|root| resolve(root, &children)).collect()
    }
}

// Each revision has one parent. Rank subtrees bottom-up without recursive calls
// or copying the entire path at every step of a long history.
fn resolve<'a>(root: &'a Record, children: &HashMap<&str, Vec<&'a Record>>) -> Value {
    let mut order = vec![root];
    let mut i = 0;
    let mut ways = HashMap::new();
    while i < order.len() {
        let r = order[i];
        i += 1;
        if let Some(next) = children.get(r.id.as_str()) {
            let list: Vec<_> = next.iter().copied().filter(|c| c.id != root.id).collect();
            order.extend(&list);
            ways.insert(&r.id, list);
        }
    }
    let done = |r: &Record| r.body.get("change").is_some_and(|c| c["state"] == "done");
    let mut rank: HashMap<&String, (bool, usize)> = HashMap::new();
    for r in order.iter().rev() {
        let mut score = (done(r), 1);
        if let Some(list) = ways.get_mut(&r.id) {
            list.sort_by_key(|c| std::cmp::Reverse(rank[&c.id]));
            if let Some(c) = list.first() {
                let (finish, len) = rank[&c.id];
                score.0 |= finish;
                score.1 += len;
            }
        }
        rank.insert(&r.id, score);
    }
    let mut task = json!({"steps":[],"needs":[],"state":"open","who":null,"step":0});
    task.as_object_mut().expect("task object").extend(
        root.body["add"]
            .as_object()
            .expect("validated task fields")
            .clone(),
    );
    if let Some(by) = root.body.get("by") {
        task["by"] = by.clone();
    }
    let mut path = HashSet::new();
    let mut r = root;
    loop {
        path.insert(&r.id);
        if let Some(change) = r.body.get("change")
            && let Ok(patch) = serde_json::from_value::<TaskChange>(change.clone())
        {
            patch.apply(&mut task, r.time);
        }
        let Some(next) = ways.get(&r.id).and_then(|v| v.first()) else {
            break;
        };
        r = next;
    }
    task["rev"] = json!(r.id);
    task["time"] = r.time.into();
    let mut stack = vec![(root, false)];
    let mut others = vec![];
    while let Some((r, visited)) = stack.pop() {
        if !visited {
            stack.push((r, true));
            if let Some(next) = ways.get(&r.id) {
                stack.extend(next.iter().rev().map(|c| (*c, false)));
            }
        } else if done(r) && !path.contains(&r.id) {
            let mut alt = json!({});
            if let Some(by) = r.body.get("by") {
                alt["who"] = by.clone();
            }
            if let Some(result) = r.body["change"].get("result") {
                alt["result"] = result.clone();
            }
            others.push(alt);
        }
    }
    task["others"] = Value::Array(others);
    task
}
