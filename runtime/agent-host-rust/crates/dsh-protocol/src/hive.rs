//! The replication kernel is synchronous. Drain events after a batch of inputs;
//! this is the scheduling boundary corresponding to the JS pump microtask.
use crate::{invalid, now_ms};
use dsh_types::{HiveNodeId, utf16_code_units_len};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io,
    time::Instant,
};

const CHUNK: usize = 16 * 1024;
const MESSAGES: usize = 64 * 1024;
pub type Journal = Vec<Vec<Value>>;
pub fn size_of(entry: &Value) -> usize {
    utf16_code_units_len(&entry.to_string())
}
pub fn allowed_feed(feed: &str) -> bool {
    feed.split_once('/').is_some_and(|(owner, name)| {
        !owner.is_empty()
            && (matches!(name, "hive" | "talk")
                || name.starts_with("t/")
                || name.starts_with("to/"))
    })
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
    pub after: u64,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub mark: Value,
    pub done: u64,
}
impl Cursor {
    fn parse(v: &Value) -> io::Result<Self> {
        if v.is_null() {
            return Ok(Self::default());
        }
        let mut c: Self = serde_json::from_value(v.clone())?;
        if v.get("done").is_none() {
            c.done = c.after
        }
        Ok(c)
    }
}
pub struct Feed {
    pub epoch: String,
    pub head: u64,
    pub floor: u64,
    floor_mark: Value,
    entries: BTreeMap<u64, (Value, usize)>,
    keys: HashMap<Value, VecDeque<u64>>,
    max_entries: usize,
}
impl Feed {
    pub fn new(epoch: String, max_entries: usize) -> Self {
        Self {
            epoch,
            head: 0,
            floor: 0,
            floor_mark: Value::Null,
            entries: BTreeMap::new(),
            keys: HashMap::new(),
            max_entries,
        }
    }
    fn restart(&mut self, epoch: String, floor: u64, mark: Value) {
        self.epoch = epoch;
        self.head = floor;
        self.floor = floor;
        self.floor_mark = mark;
        self.entries.clear();
        self.keys.clear();
    }
    fn mark_at(&self, pos: u64) -> &Value {
        self.entries
            .range(..=pos)
            .next_back()
            .map_or(&self.floor_mark, |(_, (e, _))| &e[2]["b"])
    }
    fn agrees(&self, c: &Cursor) -> bool {
        c.epoch.as_ref() == Some(&self.epoch)
            && (c.after == 0
                || c.mark.is_null()
                || (c.after <= self.head && *self.mark_at(c.after) == c.mark))
    }
    pub fn trim(&mut self, pos: u64) {
        let mark = self.mark_at(pos);
        if !mark.is_null() {
            self.floor_mark = mark.clone();
        }
        while self
            .entries
            .first_key_value()
            .is_some_and(|(p, _)| *p <= pos)
        {
            let (_, (entry, _)) = self.entries.pop_first().expect("nonempty feed");
            if let Some(key) = entry[2].get("k")
                && let Some(positions) = self.keys.get_mut(key)
            {
                positions.pop_front();
                if positions.is_empty() {
                    self.keys.remove(key);
                }
            }
        }
        self.floor = self.floor.max(pos);
    }
    fn accept(&mut self, entry: Value) {
        let pos = entry[0].as_u64().expect("validated feed position");
        if pos <= self.head {
            return;
        }
        if let Some(clear) = entry[2].get("x")
            && let Some(positions) = self.keys.remove(clear)
        {
            for p in positions {
                self.entries.remove(&p);
            }
        }
        if let Some(key) = entry[2].get("k") {
            self.keys.entry(key.clone()).or_default().push_back(pos);
        }
        let size = size_of(&entry);
        self.entries.insert(pos, (entry, size));
        self.head = pos;
        if self.entries.len() > self.max_entries {
            self.trim(*self.entries.first_key_value().expect("overfull feed").0)
        }
    }
    pub fn append(&mut self, body: Value, notes: Value) -> u64 {
        let mut entry = vec![json!(self.head + 1), body];
        if !notes.is_null() {
            entry.push(notes)
        }
        self.accept(Value::Array(entry));
        self.head
    }
    pub fn after(&self, pos: u64, max: usize) -> (Vec<Value>, usize) {
        let mut out = vec![];
        let mut bytes = 0;
        if max > 0 && pos < self.head {
            for (e, size) in self.entries.range(pos + 1..).map(|(_, v)| v) {
                out.push(e.clone());
                bytes += size;
                if bytes >= max {
                    break;
                }
            }
        }
        (out, bytes)
    }
}
struct Card {
    seq: u64,
    links: Vec<String>,
    boot: String,
    lost: Option<u64>,
}
impl Card {
    fn frame(&self, id: &str) -> Value {
        json!(["node", id, self.seq, self.links, self.boot])
    }
}
#[derive(Default)]
struct Link {
    last: u64,
    turn: u64,
    flight: usize,
    budget: f64,
    quickest: u64,
    serving: IndexMap<u64, Reader>,
}
struct Reader {
    name: String,
    rank: u8,
    cursor: Cursor,
    first: bool,
    over: bool,
    turn: u64,
    flight: usize,
    inflight: VecDeque<(u64, usize, u64)>,
}
#[derive(Clone)]
enum Mode {
    Read,
    Listen(String),
    Copy,
}
struct Sub {
    name: String,
    mode: Mode,
    cursor: Cursor,
    route: Option<(String, u64)>,
}
struct CopyState {
    sub: u64,
    head: Option<u64>,
}
#[derive(Default)]
struct Taken {
    cursor: Cursor,
    runs: HashMap<Value, u64>,
}
#[derive(Debug)]
pub enum Event {
    Frame(String, Value),
    Message(String, Value),
    Entries {
        feed: String,
        entries: Vec<Value>,
        reset: bool,
        head: Option<u64>,
        epoch: Option<String>,
        floor: Option<u64>,
    },
    Gone(String),
    Rival,
}
pub struct HiveNode {
    pub id: HiveNodeId,
    pub boot: String,
    pub journal: Journal,
    clock: Box<dyn FnMut() -> u64 + Send>,
    mint: Box<dyn FnMut() -> String + Send>,
    now: Box<dyn Fn() -> u64 + Send>,
    cards: IndexMap<String, Card>,
    links: IndexMap<String, Link>,
    rival: Option<String>,
    pub retired: bool,
    feeds: HashMap<String, Feed>,
    copies: HashMap<String, CopyState>,
    subs: IndexMap<u64, Sub>,
    next: u64,
    taken: HashMap<String, Taken>,
    events: Vec<Event>,
    policy: fn(&str, &str) -> bool,
}
impl HiveNode {
    pub fn new(id: HiveNodeId) -> Self {
        Self::restore(id, vec![]).expect("empty journal")
    }
    pub fn restore(id: HiveNodeId, journal: Journal) -> io::Result<Self> {
        let start = Instant::now();
        Self::with_sources(
            id,
            journal,
            now_ms,
            || HiveNodeId::for_boot().expect("OS randomness").0,
            move || start.elapsed().as_millis() as u64,
        )
    }
    pub fn with_sources(
        id: HiveNodeId,
        journal: Journal,
        clock: impl FnMut() -> u64 + Send + 'static,
        mut mint: impl FnMut() -> String + Send + 'static,
        now: impl Fn() -> u64 + Send + 'static,
    ) -> io::Result<Self> {
        let mut node = Self {
            id,
            boot: mint(),
            clock: Box::new(clock),
            mint: Box::new(mint),
            now: Box::new(now),
            journal,
            cards: IndexMap::new(),
            links: IndexMap::new(),
            rival: None,
            retired: false,
            feeds: HashMap::new(),
            copies: HashMap::new(),
            subs: IndexMap::new(),
            next: 0,
            taken: HashMap::new(),
            events: vec![],
            policy: |_, name| allowed_feed(name),
        };
        node.recover()?;
        node.introduce(0);
        Ok(node)
    }
    /// For trusted in-process links. The gateway additionally checks its own allowlist.
    pub fn set_policy(&mut self, may: fn(&str, &str) -> bool) {
        self.policy = may;
    }
    fn recover(&mut self) -> io::Result<()> {
        let mut pending = IndexMap::new();
        for row in self.journal.iter().flatten() {
            let pos = row["pos"].as_u64().unwrap_or_default();
            let notes = &row["notes"];
            if let Some(name) = row["feed"].as_str() {
                let epoch = string(&row["epoch"])?;
                self.feeds
                    .entry(format!("{}/{name}", self.id.0))
                    .or_insert_with(|| Feed::new(epoch.into(), usize::MAX))
                    .append(row["body"].clone(), notes.clone());
            } else if let Some(name) = row["trim"].as_str() {
                self.feeds
                    .get_mut(&format!("{}/{name}", self.id.0))
                    .ok_or_else(|| invalid("missing feed"))?
                    .trim(pos);
            } else if let Some(name) = row["renew"].as_str() {
                self.feeds
                    .get_mut(&format!("{}/{name}", self.id.0))
                    .ok_or_else(|| invalid("missing feed"))?
                    .epoch = string(&row["epoch"])?.into();
            } else if let Some(from) = row["from"].as_str() {
                let t = self.taken.entry(from.into()).or_default();
                t.cursor = Cursor {
                    epoch: Some(string(&row["epoch"])?.into()),
                    after: pos,
                    done: pos,
                    mark: notes["b"].clone(),
                };
                t.runs.insert(notes["b"].clone(), pos);
                pending.insert((from.to_owned(), notes["b"].clone(), pos), row.clone());
            } else if let Some(from) = row["act"].as_str() {
                pending.shift_remove(&(from.to_owned(), notes["b"].clone(), pos));
            }
        }
        for ((from, _, pos), row) in pending {
            self.act(&from, pos, &row["body"], &row["notes"])
        }
        Ok(())
    }
    fn act(&mut self, from: &str, pos: u64, body: &Value, notes: &Value) {
        self.events
            .push(Event::Message(from.to_owned(), body.clone()));
        self.journal.push(vec![
            json!({"act":from,"pos":pos,"notes":notes,"effect":body}),
        ]);
    }
    pub fn own(&mut self, name: &str, max: usize) -> &mut Feed {
        self.feeds
            .entry(format!("{}/{name}", self.id.0))
            .or_insert_with(|| Feed::new((self.mint)(), max))
    }
    pub fn feed(&self, full_name: &str) -> Option<&Feed> {
        self.feeds.get(full_name)
    }
    pub fn put(&mut self, name: &str, body: Value, notes: Value, max_entries: usize) -> u64 {
        self.own(name, max_entries).append(body, notes)
    }
    pub fn append(&mut self, name: &str, body: Value, mut notes: Value) -> u64 {
        notes["b"] = json!(self.boot);
        let epoch = self.own(name, usize::MAX).epoch.clone();
        self.journal.push(vec![
            json!({"feed":name,"epoch":epoch,"body":body,"notes":notes}),
        ]);
        self.put(name, body, notes, usize::MAX)
    }
    pub fn send(&mut self, to: &str, body: Value) -> u64 {
        self.append(&format!("to/{to}"), body, Value::Null)
    }
    pub fn forget(&mut self, peer: &str) {
        let name = format!("to/{peer}");
        if let Some(feed) = self.feeds.get_mut(&format!("{}/{name}", self.id.0))
            && feed.head > feed.floor
        {
            feed.trim(feed.head);
            self.journal
                .push(vec![json!({"trim":name,"pos":feed.head})]);
        }
    }
    fn post(&mut self, peer: &str, frame: Value) {
        if self.links.contains_key(peer) {
            self.events.push(Event::Frame(peer.into(), frame));
        }
    }
    fn introduce(&mut self, min: u64) {
        if self.retired {
            return;
        }
        let id = self.id.0.clone();
        let seq = (self.clock)()
            .max(self.cards.get(&id).map_or(1, |c| c.seq.saturating_add(1)))
            .max(min.saturating_add(1));
        self.learn(
            id,
            Card {
                seq,
                links: self.links.keys().cloned().collect(),
                boot: self.boot.clone(),
                lost: None,
            },
            None,
        );
    }
    fn learn(&mut self, id: String, card: Card, from: Option<&str>) {
        let seq = self.cards.get(&id).map(|c| c.seq);
        if id == self.id.0 && from.is_some() {
            if card.boot != self.boot && seq.is_none_or(|n| card.seq >= n) {
                if self.rival.as_ref() == Some(&card.boot) {
                    self.retired = true;
                    self.links.clear();
                    self.events.push(Event::Rival);
                } else {
                    self.rival = Some(card.boot);
                    self.introduce(card.seq)
                }
            }
            return;
        }
        if seq.is_some_and(|n| n >= card.seq) {
            return;
        }
        for peer in self.links.keys() {
            if Some(peer.as_str()) != from {
                self.events
                    .push(Event::Frame(peer.clone(), card.frame(&id)));
            }
        }
        self.cards.insert(id, card);
        let now = (self.now)();
        for k in self.cards.keys().cloned().collect::<Vec<_>>() {
            let reachable = self.reaches(&k);
            let c = self.cards.get_mut(&k).expect("known card");
            if reachable {
                c.lost = None
            } else if now.saturating_sub(*c.lost.get_or_insert(now)) > 600_000 {
                self.cards.shift_remove(&k);
            }
        }
        let moves: Vec<_> = self
            .subs
            .iter()
            .filter_map(|(&id, sub)| {
                let route = self.route(owner(&sub.name));
                (route != sub.route.as_ref().map(|r| r.0.clone())).then_some((id, route))
            })
            .collect();
        for (id, route) in moves {
            self.leave(id);
            if let Some(peer) = route {
                self.open(id, &peer)
            }
        }
    }
    fn route(&self, to: &str) -> Option<String> {
        if self.links.contains_key(to) {
            return Some(to.into());
        }
        let mut seen = HashSet::from([to]);
        let mut queue = VecDeque::from([to]);
        while let Some(id) = queue.pop_front() {
            if let Some(card) = self.cards.get(id) {
                for peer in &card.links {
                    if seen.contains(peer.as_str())
                        || !self
                            .cards
                            .get(peer)
                            .is_some_and(|c| c.links.iter().any(|p| p == id))
                    {
                        continue;
                    }
                    if peer == &self.id.0 {
                        return self.links.contains_key(id).then(|| id.to_owned());
                    }
                    seen.insert(peer);
                    queue.push_back(peer);
                }
            }
        }
        None
    }
    pub fn reaches(&self, id: &str) -> bool {
        id == self.id.0 || self.route(id).is_some()
    }
    pub fn link(&mut self, peer: &str) {
        if self.retired {
            return;
        }
        self.disconnect(peer);
        self.links.insert(
            peer.into(),
            Link {
                budget: CHUNK as f64,
                quickest: u64::MAX,
                ..Default::default()
            },
        );
        for (id, c) in &self.cards {
            if *id != self.id.0 {
                self.events.push(Event::Frame(peer.into(), c.frame(id)))
            }
        }
        self.introduce(0);
    }
    pub fn disconnect(&mut self, peer: &str) {
        if let Some(link) = self.links.shift_remove(peer) {
            for reader in link.serving.into_values() {
                self.release(&reader.name);
            }
            self.introduce(0)
        }
    }
    fn open(&mut self, id: u64, peer: &str) {
        let link = self.links.get_mut(peer).expect("connected peer");
        link.last += 1;
        let ch = link.last;
        let sub = &mut self.subs[&id];
        sub.route = Some((peer.into(), ch));
        let cursor = if sub.cursor.epoch.is_some() {
            json!(sub.cursor)
        } else {
            json!({})
        };
        let frame = json!(["open", ch, sub.name, cursor]);
        self.post(peer, frame)
    }
    fn leave(&mut self, id: u64) {
        if let Some((peer, ch)) = self.subs[&id].route.take() {
            self.post(&peer, json!(["close", ch]))
        }
    }
    pub fn unsubscribe(&mut self, id: u64) {
        if self.subs.contains_key(&id) {
            self.leave(id);
            self.subs.shift_remove(&id);
        }
    }
    fn start(&mut self, name: &str, cursor: Cursor, mode: Mode) -> u64 {
        self.next += 1;
        let id = self.next;
        self.subs.insert(
            id,
            Sub {
                name: name.into(),
                mode,
                cursor,
                route: None,
            },
        );
        if let Some(peer) = self.route(owner(name)) {
            self.open(id, &peer)
        }
        id
    }
    pub fn subscribe(&mut self, name: &str, cursor: Cursor) -> u64 {
        self.start(name, cursor, Mode::Read)
    }
    pub fn cursor(&self, id: u64) -> Option<&Cursor> {
        self.subs.get(&id).map(|s| &s.cursor)
    }
    pub fn listen(&mut self, from: &str) -> u64 {
        let cursor = self
            .taken
            .get(from)
            .map(|t| t.cursor.clone())
            .unwrap_or_default();
        self.start(
            &format!("{from}/to/{}", self.id.0),
            cursor,
            Mode::Listen(from.into()),
        )
    }
    pub fn receive(&mut self, peer: &str, f: Value) -> io::Result<()> {
        if !self.links.contains_key(peer) {
            return Ok(());
        }
        let kind = string(&f[0])?;
        if kind == "node" {
            let id = string(&f[1])?.to_owned();
            let card = Card {
                seq: number(&f[2])?,
                links: serde_json::from_value(f[3].clone())?,
                boot: string(&f[4])?.into(),
                lost: None,
            };
            self.learn(id, card, Some(peer));
            return Ok(());
        }
        if !matches!(kind, "open" | "data" | "ack" | "close") {
            return Ok(());
        }
        let ch = number(&f[1])?;
        match kind {
            "open" => self.serve(peer, ch, string(&f[2])?, Cursor::parse(&f[3])?),
            "data" => self.take(peer, ch, &f[2], &f[3])?,
            "ack" => self.ack(peer, ch, string(&f[2])?, number(&f[3])?),
            "close" => self.stop(peer, ch),
            _ => (),
        }
        Ok(())
    }
    fn serve(&mut self, peer: &str, ch: u64, name: &str, from: Cursor) {
        let own = local(name);
        let mine = owner(name) == self.id.0;
        let addressed = own.starts_with("to/");
        if !(self.policy)(peer, name)
            || (mine && !addressed && !self.feeds.contains_key(name))
            || self.links[peer].serving.contains_key(&ch)
        {
            self.post(peer, json!(["data", ch, null]));
            return;
        }
        if mine {
            self.own(own, usize::MAX);
        } else {
            self.copy(name, &from)
        }
        let feed = self.feeds.get_mut(name).expect("registered feed");
        let agrees = feed.agrees(&from);
        if mine && !agrees && from.epoch.as_ref() == Some(&feed.epoch) {
            feed.epoch = (self.mint)();
            self.journal
                .push(vec![json!({"renew":own,"epoch":feed.epoch})]);
        }
        let rank = if addressed {
            0
        } else if own.starts_with("b/") {
            2
        } else {
            1
        };
        let done = from.done;
        let reader = Reader {
            name: name.into(),
            rank,
            first: true,
            over: !agrees,
            turn: 0,
            flight: 0,
            inflight: VecDeque::new(),
            cursor: from,
        };
        self.links[peer].serving.insert(ch, reader);
        if addressed && agrees {
            self.acknowledge(name, done)
        }
    }
    fn copy(&mut self, name: &str, c: &Cursor) {
        if let Some(copy) = self.copies.get(name) {
            let id = copy.sub;
            let f = self.feeds.get_mut(name).expect("registered feed");
            let need = if f.agrees(c) { c.after } else { 0 };
            if need >= f.floor {
                return;
            }
            let mark = if need == 0 {
                Value::Null
            } else {
                c.mark.clone()
            };
            f.restart(f.epoch.clone(), need, mark.clone());
            self.leave(id);
            let sub = &mut self.subs[&id];
            sub.cursor.after = need;
            sub.cursor.mark = mark;
            if let Some(peer) = self.route(owner(name)) {
                self.open(id, &peer)
            }
            return;
        }
        let mut feed = Feed::new(String::new(), usize::MAX);
        feed.restart(c.epoch.clone().unwrap_or_default(), c.after, c.mark.clone());
        self.feeds.insert(name.into(), feed);
        let sub = self.start(name, c.clone(), Mode::Copy);
        self.copies
            .insert(name.into(), CopyState { sub, head: None });
    }
    fn done(&mut self, id: u64, pos: u64) {
        let sub = &mut self.subs[&id];
        if pos <= sub.cursor.done {
            return;
        }
        sub.cursor.done = pos;
        if let Some((peer, ch)) = sub.route.clone() {
            let frame = json!(["ack", ch, sub.cursor.epoch, pos]);
            self.post(&peer, frame)
        }
    }
    fn take(&mut self, peer: &str, ch: u64, entries: &Value, first: &Value) -> io::Result<()> {
        let Some((&id, sub)) = self
            .subs
            .iter_mut()
            .find(|(_, s)| s.route.as_ref().is_some_and(|(p, c)| p == peer && *c == ch))
        else {
            return Ok(());
        };
        let name = sub.name.clone();
        if entries.is_null() {
            let sub = self.subs.shift_remove(&id).expect("active subscription");
            match sub.mode {
                Mode::Read => self.events.push(Event::Gone(name)),
                Mode::Listen(_) => (),
                Mode::Copy => {
                    let readers: Vec<_> = self
                        .links
                        .iter()
                        .flat_map(|(p, l)| {
                            l.serving
                                .iter()
                                .filter(|(_, r)| r.name == name)
                                .map(|(&c, _)| (p.clone(), c))
                        })
                        .collect();
                    for (p, c) in readers {
                        self.post(&p, json!(["data", c, null]));
                        self.stop(&p, c);
                    }
                }
            }
            return Ok(());
        }
        let entries = entries.as_array().ok_or_else(|| invalid("bad entries"))?;
        for e in entries {
            number(&e[0])?;
        }
        let reset = first.get("epoch").is_some();
        let floor = first["floor"].as_u64();
        let head = first["head"].as_u64();
        if reset {
            sub.cursor = Cursor {
                epoch: Some(string(&first["epoch"])?.into()),
                after: floor.unwrap_or(0),
                ..Default::default()
            };
        }
        if let Some(last) = entries.last() {
            sub.cursor.after = number(&last[0])?;
            sub.cursor.mark = last[2]["b"].clone();
        }
        let epoch = sub.cursor.epoch.clone();
        let after = sub.cursor.after;
        match sub.mode.clone() {
            Mode::Read => self.events.push(Event::Entries {
                feed: name,
                entries: entries.clone(),
                reset,
                head,
                epoch,
                floor,
            }),
            Mode::Listen(from) => {
                for entry in entries {
                    let pos = number(&entry[0])?;
                    let notes = &entry[2];
                    let body = &entry[1];
                    let mark = notes["b"].clone();
                    let t = self.taken.entry(from.clone()).or_default();
                    if pos <= *t.runs.get(&mark).unwrap_or(&0) {
                        continue;
                    }
                    t.runs.insert(mark.clone(), pos);
                    t.cursor = Cursor {
                        epoch: epoch.clone(),
                        after: pos,
                        done: pos,
                        mark,
                    };
                    self.journal.push(vec![
                        json!({"from":from,"epoch":epoch,"pos":pos,"body":body,"notes":notes}),
                    ]);
                    self.act(&from, pos, body, notes);
                }
            }
            Mode::Copy => {
                let copy = self.copies.get_mut(&name).expect("active copy");
                copy.head = head.or(copy.head);
                let feed = self.feeds.get_mut(&name).expect("registered feed");
                if reset {
                    feed.restart(
                        epoch.expect("reset includes epoch"),
                        floor.unwrap_or(0),
                        Value::Null,
                    );
                    for reader in self
                        .links
                        .values_mut()
                        .flat_map(|l| l.serving.values_mut())
                        .filter(|r| r.name == name)
                    {
                        reader.over = true;
                    }
                }
                for e in entries {
                    feed.accept(e.clone())
                }
                if local(&name).starts_with("to/") {
                    return Ok(());
                }
            }
        }
        if !entries.is_empty() {
            self.done(id, after)
        }
        Ok(())
    }
    fn ack(&mut self, peer: &str, ch: u64, epoch: &str, pos: u64) {
        let (rank, name) = {
            let l = &mut self.links[peer];
            let Some(r) = l.serving.get_mut(&ch) else {
                return;
            };
            if r.over || r.cursor.epoch.as_deref() != Some(epoch) || pos > r.cursor.after {
                return;
            }
            while r.inflight.front().is_some_and(|(p, _, _)| *p <= pos) {
                let (_, bytes, sent) = r.inflight.pop_front().expect("acknowledged entry");
                r.flight -= bytes;
                if r.rank > 0 {
                    let full = l.flight as f64 > l.budget / 2.;
                    let took = (self.now)().saturating_sub(sent);
                    l.flight -= bytes;
                    l.quickest = l.quickest.min(took);
                    if took > l.quickest.saturating_add(150) {
                        l.budget = (l.budget * 0.8).max(2048.)
                    } else if full {
                        l.budget = (l.budget + bytes as f64).min(1048576.)
                    }
                }
            }
            r.cursor.done = r.cursor.done.max(pos);
            (r.rank, r.name.clone())
        };
        if rank == 0 {
            self.acknowledge(&name, pos)
        } else {
            self.release(&name)
        }
    }
    fn acknowledge(&mut self, name: &str, pos: u64) {
        if let Some(copy) = self.copies.get(name) {
            self.done(copy.sub, pos);
            self.release(name);
        } else if let Some(f) = self.feeds.get_mut(name)
            && pos > f.floor
            && pos <= f.head
        {
            self.journal
                .push(vec![json!({"trim":local(name),"pos":pos})]);
            f.trim(pos);
        }
    }
    fn stop(&mut self, peer: &str, ch: u64) {
        let l = &mut self.links[peer];
        if let Some(r) = l.serving.shift_remove(&ch) {
            if r.rank != 0 {
                l.flight -= r.flight;
            }
            self.release(&r.name)
        }
    }
    fn release(&mut self, name: &str) {
        let Some(copy) = self.copies.get(name) else {
            return;
        };
        let mut readers = self
            .links
            .values()
            .flat_map(|l| l.serving.values())
            .filter(|r| r.name == name)
            .peekable();
        if readers.peek().is_none() {
            self.unsubscribe(copy.sub);
            self.copies.remove(name);
            self.feeds.remove(name);
            return;
        }
        // Keep a relayed copy only until every downstream reader has consumed it.
        let f = self.feeds.get_mut(name).expect("registered feed");
        let mut through = f.head;
        for r in readers {
            if r.over {
                return;
            }
            through = through.min(r.cursor.done);
        }
        if through > f.floor {
            f.trim(through)
        }
    }
    pub fn drain(&mut self) -> Vec<Event> {
        for (peer, link) in &mut self.links {
            for rank in 0..=2 {
                loop {
                    let mut waiting: Vec<_> = link
                        .serving
                        .iter()
                        .filter(|(_, r)| r.rank == rank)
                        .map(|(&ch, r)| (r.turn, ch))
                        .collect();
                    waiting.sort_unstable();
                    let mut progress = false;
                    for (_, ch) in waiting {
                        let reader = &link.serving[&ch];
                        let name = &reader.name;
                        let feed = &self.feeds[name];
                        let head = match self.copies.get(name) {
                            Some(c) => match c.head {
                                None => continue,
                                Some(h) => h.max(feed.head),
                            },
                            None => feed.head,
                        };
                        if let Some(frame) = link.step(ch, feed, head, (self.now)()) {
                            self.events.push(Event::Frame(peer.clone(), frame));
                            progress = true;
                        }
                    }
                    if !progress {
                        break;
                    }
                }
            }
        }
        std::mem::take(&mut self.events)
    }
    pub fn flight(&self, peer: &str) -> Option<(usize, f64)> {
        self.links.get(peer).map(|l| (l.flight, l.budget))
    }
}
impl Link {
    fn step(&mut self, ch: u64, feed: &Feed, head: u64, now: u64) -> Option<Value> {
        let r = &mut self.serving[&ch];
        let over =
            r.over || r.cursor.epoch.as_ref() != Some(&feed.epoch) || r.cursor.after < feed.floor;
        if over {
            if r.rank != 0 {
                self.flight -= r.flight;
            }
            r.cursor = Cursor {
                epoch: Some(feed.epoch.clone()),
                after: feed.floor,
                done: feed.floor,
                mark: Value::Null,
            };
            r.over = false;
            r.flight = 0;
            r.inflight.clear();
        } else if !r.first && r.cursor.after >= feed.head {
            return None;
        }
        let room = if r.rank == 0 {
            MESSAGES.saturating_sub(r.flight)
        } else {
            (self.budget.ceil() as usize).saturating_sub(self.flight)
        };
        let (entries, bytes) = feed.after(r.cursor.after, CHUNK.min(room));
        if let Some(last) = entries.last() {
            r.cursor.after = last[0].as_u64().expect("validated cursor position");
            r.flight += bytes;
            if r.rank != 0 {
                self.flight += bytes;
            }
            r.inflight.push_back((r.cursor.after, bytes, now));
        } else if !over && !r.first {
            if room > 0 {
                r.cursor.after = feed.head
            }
            return None;
        }
        let mut frame = vec![json!("data"), json!(ch), Value::Array(entries)];
        if over {
            frame.push(json!({"head":head,"epoch":feed.epoch,"floor":feed.floor}))
        } else if r.first {
            frame.push(json!({"head":head}))
        }
        r.first = false;
        self.turn += 1;
        r.turn = self.turn;
        Some(Value::Array(frame))
    }
}
fn string(v: &Value) -> io::Result<&str> {
    v.as_str().ok_or_else(|| invalid("expected string"))
}
fn number(v: &Value) -> io::Result<u64> {
    v.as_u64()
        .ok_or_else(|| invalid("expected unsigned integer"))
}
fn owner(name: &str) -> &str {
    name.split_once('/').map_or("", |p| p.0)
}
fn local(name: &str) -> &str {
    name.split_once('/').map_or(name, |p| p.1)
}

use crate::wire::WireStream;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
/// Gateway JSON-lines envelope. Link routing stays in HiveNode, not in the socket.
pub struct HiveLink {
    pub peer: String,
    io: BufReader<WireStream>,
    partial: Vec<u8>,
}
impl HiveLink {
    pub async fn connect(stream: WireStream, id: &HiveNodeId) -> io::Result<Self> {
        if stream.service != "hive" {
            return Err(invalid("not a hive stream"));
        }
        let mut link = Self {
            peer: String::new(),
            io: BufReader::new(stream),
            partial: vec![],
        };
        link.write(&json!({"node":id})).await?;
        let hello = link.read().await?;
        let peer = string(&hello["node"])?;
        if peer.is_empty() || utf16_code_units_len(peer) > 100 || peer == id.0 {
            return Err(invalid("invalid hive peer"));
        }
        link.peer = peer.to_owned();
        Ok(link)
    }
    pub async fn read(&mut self) -> io::Result<Value> {
        const LIMIT: usize = 8 * 1024 * 1024;
        loop {
            let bytes = self.io.fill_buf().await?;
            if bytes.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let end = bytes.iter().position(|b| *b == b'\n');
            let len = end.unwrap_or(bytes.len());
            if self.partial.len() + len > 3 * LIMIT {
                return Err(invalid("hive line too long"));
            }
            self.partial.extend(&bytes[..len]);
            self.io.consume(len + usize::from(end.is_some()));
            if end.is_some() && !self.partial.is_empty() {
                let raw = std::str::from_utf8(&self.partial).map_err(io::Error::other)?;
                if utf16_code_units_len(raw) > LIMIT {
                    return Err(invalid("hive line too long"));
                }
                let frame = serde_json::from_str(raw)?;
                self.partial.clear();
                return Ok(frame);
            }
        }
    }
    pub async fn write(&mut self, value: &Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        self.io.get_mut().write_all(&bytes).await
    }
    pub async fn receive(&mut self, node: &mut HiveNode) -> io::Result<()> {
        let f = self.read().await?;
        if f[0] == "open" && !f[2].as_str().is_some_and(allowed_feed) {
            return self.write(&json!(["data", f[1], null])).await;
        }
        node.receive(&self.peer, f)
    }
}
