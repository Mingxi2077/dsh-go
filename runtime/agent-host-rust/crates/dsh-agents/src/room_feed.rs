use super::Room;
use crate::{now, uid};
use dsh_protocol::room_log::{CHAT_HISTORY_LIMIT, Record, RoomLog, before};
use dsh_types::HiveHostId;
use serde_json::{Map, Value, json};

impl RoomLog for Room {
    fn draft(&self, body: Map<String, Value>) -> Record {
        Record {
            id: uid(),
            at: (
                self.records.last().map_or(1, |r| r.at.0 + 1),
                self.host.clone(),
            ),
            time: now(),
            body,
        }
    }
    fn know(&mut self, record: Record) -> bool {
        if self.records.iter().any(|r| r.id == record.id) {
            return false;
        }
        let at = self.records.partition_point(|r| before(r, &record).is_lt());
        self.records.insert(at, record);
        true
    }
    fn all(&self) -> Vec<&Record> {
        self.records.iter().collect()
    }
    fn board(&self) -> Vec<Value> {
        self.tasks.values().cloned().collect()
    }
}
impl Room {
    pub(super) fn compact_chat(&mut self) -> bool {
        let mut excess = self
            .records
            .iter()
            .filter(|r| r.plain_chat())
            .count()
            .saturating_sub(CHAT_HISTORY_LIMIT);
        if excess == 0 {
            return false;
        }
        // Messages mirror every `say` record, including those exempt from rotation.
        let mut messages = std::mem::take(&mut self.messages).into_iter();
        self.records.retain(|record| {
            if !record.is_chat() {
                return true;
            }
            let message = messages.next();
            if excess > 0 && record.plain_chat() {
                excess -= 1;
                return false;
            }
            self.messages.extend(message);
            true
        });
        true
    }
    pub(super) fn append(&mut self, mut body: Value) -> String {
        if body.get("by").is_none() {
            body["by"] = "you".into()
        }
        let record = self.draft(body.as_object().expect("record body").clone());
        let id = record.id.clone();
        self.records.push(record);
        id
    }
    pub(super) fn updates(&mut self, before: Option<&Self>) {
        if self.deleted() {
            return;
        }
        if before.is_none() && self.records.is_empty() {
            self.append(json!({"open":{"title":self.title,"cwd":self.cwd}}));
        }
        for (id, seat) in self.seats.clone() {
            if let Some(prev) = before.and_then(|old| old.seats.get(&id)) {
                if prev["mode"] != seat["mode"]
                    && before.and_then(|r| r.reset_id(&id)) == self.reset_id(&id)
                {
                    self.append(json!({"seatMode":{"seat":id,"mode":seat["mode"]}}));
                }
            } else {
                self.append(json!({"seat":{"id":id,"agent":seat["agent"],"label":seat["agent"],"node":self.host,"mode":seat["mode"]}}));
            }
        }
        if before.is_some_and(|old| old.paused != self.paused) {
            self.append(json!({"paused":self.paused}));
        }
        for n in before.map_or(0, |r| r.messages.len())..self.messages.len() {
            let m = &self.messages[n];
            let mut row = json!({"by":m["from"],"say":m["text"],"to":m["to"].as_str().filter(|v|!v.is_empty()).into_iter().collect::<Vec<_>>()});
            for k in ["kind", "ask"] {
                if let Some(value) = m.get(k) {
                    row[k] = value.clone();
                }
            }
            if n == 0 {
                row["start"] = true.into()
            }
            if m["files"].is_array() {
                row["files"] = m["files"].clone()
            }
            self.append(row);
        }
        for (id, mut t) in self.tasks.clone() {
            let old = before.and_then(|r| r.tasks.get(&id));
            if old == Some(&t) {
                continue;
            }
            let rev = if let Some(old) = old {
                old["rev"].clone()
            } else {
                json!(self.append(json!({"add":{"id":id,"title":t["title"],"details":t["details"],"steps":t["steps"],"needs":t["needs"],"for":t["for"]}})))
            };
            if old.is_none() && t["state"] == "free" {
                self.tasks.get_mut(&id).expect("existing task")["rev"] = rev;
                continue;
            }
            for k in ["id", "rev", "revision"] {
                t.as_object_mut().expect("task object").remove(k);
            }
            if t["state"] == "free" {
                t["state"] = "open".into()
            }
            if let Some(done) = t.get("done").cloned() {
                t["result"] = done
            }
            let next = self.append(json!({"task":id,"on":rev,"change":t}));
            self.tasks.get_mut(&id).expect("existing task")["rev"] = next.into();
        }
        self.compact_chat();
    }
}
pub(super) fn load_host(root: &std::path::Path) -> std::io::Result<HiveHostId> {
    let path = root.join("room-host");
    if path.exists() {
        return Ok(HiveHostId(std::fs::read_to_string(path)?));
    }
    let host = HiveHostId::mint().map_err(std::io::Error::other)?;
    crate::files::save(&path, host.0.as_bytes())?;
    Ok(host)
}

impl super::RoomsCoordinator {
    pub(crate) fn heard(&self, from: &str, to: &str, kind: &str, text: &str, ask: Option<&str>) {
        let mut row = json!({"time":now(),"from":from,"to":to,"kind":kind,"text":text.trim().chars().take(4000).collect::<String>()});
        if let Some(id) = ask {
            row["ask"] = id.into();
        }
        let shared = self
            .rooms
            .lock()
            .expect("rooms lock poisoned")
            .values()
            .find_map(|room| {
                let seat = |key: &str| {
                    room.seats
                        .iter()
                        .find(|(_, v)| v["key"] == key)
                        .map(|(id, _)| id.clone())
                };
                Some((room.id.clone(), room.turn_fence(), seat(from)?, seat(to)?))
            });
        // The send has already completed; a history write failure cannot revoke it.
        let result = if let Some((id, fence, a, b)) = shared {
            self.edit(|rooms| {
                if let Some(room) = rooms.get_mut(&id).filter(|r| r.check(&fence)) {
                    row["from"] = a.into();
                    row["to"] = b.into();
                    room.messages.push(row);
                }
                Ok(())
            })
        } else {
            let mut talk = self.talk.lock().expect("talk lock poisoned");
            talk.push(row);
            let remove = talk.len().saturating_sub(500);
            talk.drain(..remove);
            self.changed.send_modify(|n| *n += 1);
            crate::files::save(
                &self.file.with_file_name("talk.json"),
                &serde_json::to_vec(&*talk).expect("JSON chat entries"),
            )
            .map_err(Into::into)
        };
        if let Err(e) = result {
            eprintln!("save talk: {e}");
        }
    }
}

use dsh_storage::{CoreStore, Mutation, Table};
use std::{collections::BTreeMap, io};
impl super::RoomsCoordinator {
    pub(crate) fn restore(&mut self, store: CoreStore) -> io::Result<()> {
        let rows = |table| store.rows(table).map_err(io::Error::other);
        let rooms = self.rooms.get_mut().expect("rooms lock poisoned");
        let mut legacy = BTreeMap::<String, Vec<Record>>::new();
        let mut records: BTreeMap<_, _> = rows(Table::RoomRecords)?.into_iter().collect();
        for (key, record) in rows(Table::RoomOrder)? {
            let (id, _) = key
                .split_once('/')
                .ok_or_else(|| io::Error::other("missing room id"))?;
            let key = format!(
                "{id}/{}",
                record
                    .as_str()
                    .ok_or_else(|| io::Error::other("invalid record id"))?
            );
            let mut value = records
                .remove(&key)
                .ok_or_else(|| io::Error::other("missing room record"))?;
            // Early journals predate Lamport stamps; retain the persisted order as their clock.
            let history = legacy.entry(id.to_owned()).or_default();
            if value.get("at").is_none() {
                value["at"] = json!([history.len() + 1, self.host]);
            }
            if value.get("time").is_none() {
                value["time"] = json!(0);
            }
            history.push(serde_json::from_value(value)?);
        }
        let mut prune = Mutation::default();
        for (id, mut state) in rows(Table::Rooms)? {
            if let Some(snapshot) = state.get("desktop") {
                let mut room: Room = serde_json::from_value(snapshot.clone())?;
                if room.compact_chat() {
                    state["desktop"] = json!(room);
                    prune.put(Table::Rooms, &id, state);
                }
                room.budget = crate::peers::AskRoot::room();
                for seat in room.seats.values_mut() {
                    seat["key"] = Value::Null;
                }
                rooms.insert(id, room);
            } else if let Some(records) = legacy.remove(&id) {
                let mut room = Room::replica(id.clone(), self.host.clone());
                room.merge(records);
                rooms.insert(id, room);
            }
        }
        let mut retained = std::collections::HashSet::new();
        for (id, room) in rooms.iter() {
            for record in &room.records {
                retained.insert(format!("{id}/{}", record.id));
            }
        }
        for (key, _) in rows(Table::RoomRecords)? {
            if let Some((id, _)) = key.split_once('/') {
                let id = id.to_owned();
                if rooms.contains_key(&id) && !retained.contains(&key) {
                    prune.delete(Table::RoomRecords, key);
                }
            }
        }
        for (key, value) in rows(Table::RoomOrder)? {
            let Some((id, _)) = key.split_once('/') else {
                continue;
            };
            if rooms.contains_key(id) {
                let record = value
                    .as_str()
                    .ok_or_else(|| io::Error::other("invalid room record id"))?;
                if !retained.contains(&format!("{id}/{record}")) {
                    prune.delete(Table::RoomOrder, key);
                }
            }
        }
        if !prune.writes.is_empty() {
            let _ = store.commit(prune).map_err(io::Error::other)?;
        }
        if self.talk.get_mut().expect("talk lock poisoned").is_empty() {
            *self.talk.get_mut().expect("talk lock poisoned") = rows(Table::FeedEntries)?
                .into_iter()
                .filter_map(|(k, v)| k.starts_with("talk/").then_some(v))
                .collect();
        }
        self.store = Some(store);
        Ok(())
    }
    pub(super) fn persist(
        &self,
        old: &BTreeMap<String, Room>,
        next: &BTreeMap<String, Room>,
    ) -> Result<(), crate::ChannelError> {
        let Some(store) = &self.store else {
            return Ok(crate::files::save(
                &self.file,
                &serde_json::to_vec(next).map_err(crate::failed)?,
            )?);
        };
        let mut m = Mutation::default();
        for (id, r) in next {
            let prior = old.get(id);
            let snapshot = json!(r);
            if prior.is_some_and(|p| json!(p) == snapshot) {
                continue;
            }
            m.put(Table::Rooms, id, json!({"desktop":snapshot}));
            let known: std::collections::HashSet<_> = prior
                .into_iter()
                .flat_map(|p| p.records.iter().map(|r| &r.id))
                .collect();
            if let Some(prior) = prior {
                let current: std::collections::HashSet<_> =
                    r.records.iter().map(|rec| rec.id.as_str()).collect();
                for rec in prior
                    .records
                    .iter()
                    .filter(|rec| !current.contains(rec.id.as_str()))
                {
                    m.delete(Table::RoomRecords, format!("{id}/{}", rec.id));
                    m.delete(
                        Table::RoomOrder,
                        format!("{id}/r{:020}-{}", rec.at.0, rec.id),
                    );
                }
            }
            for rec in r.records.iter().filter(|rec| !known.contains(&rec.id)) {
                m.put(Table::RoomRecords, format!("{id}/{}", rec.id), json!(rec));
                m.put(
                    Table::RoomOrder,
                    format!("{id}/r{:020}-{}", rec.at.0, rec.id),
                    json!(rec.id),
                );
            }
        }
        if !m.writes.is_empty() {
            let _ = store.commit(m).map_err(crate::failed)?;
        }
        let deleted: Vec<_> = old
            .keys()
            .filter(|id| !next.contains_key(*id))
            .map(String::as_str)
            .collect();
        if !deleted.is_empty() {
            store.expire_rooms(&deleted).map_err(crate::failed)?;
        }
        Ok(())
    }
    pub async fn merge_records(
        &self,
        hub: &crate::Hub,
        id: &str,
        records: Vec<Record>,
    ) -> Result<(), crate::ChannelError> {
        if records.is_empty() {
            return Ok(());
        }
        if id.is_empty() || id.contains(['/', '\\', ':', '\0']) || id.ends_with([' ', '.']) {
            return Err(crate::bad("invalid room id"));
        }
        let serial = {
            let mut rooms = self.rooms.lock().expect("rooms lock poisoned");
            if let Some(room) = rooms.get(id) {
                room.opening.clone()
            } else {
                let mut next = rooms.clone();
                let mut room = Room::replica(id.into(), self.host.clone());
                if room.merge(records) {
                    next.insert(id.into(), room);
                    self.commit_rooms(&mut rooms, next)?;
                }
                return Ok(());
            }
        };
        let _guard = serial.lock().await;
        let changes = {
            let rooms = self.rooms.lock().expect("rooms lock poisoned");
            let Some(old) = rooms.get(id) else {
                return Ok(());
            };
            let mut projected = old.clone();
            if !projected.merge(records.clone()) {
                return Ok(());
            }
            let resets: std::collections::HashSet<_> = projected
                .seats
                .keys()
                .filter(|id| projected.reset_id(id) != old.reset_id(id))
                .cloned()
                .collect();
            projected
                .seats
                .into_iter()
                .filter_map(|(id, seat)| {
                    if resets.contains(&id) {
                        return None;
                    }
                    let prev = old.seats.get(&id)?;
                    let key = prev["key"].as_str()?;
                    (prev["mode"] != seat["mode"]).then(|| (key.to_owned(), seat))
                })
                .collect::<Vec<_>>()
        };
        for (key, seat) in changes {
            Self::apply_seat_mode(hub, Some(&key), &seat).await?;
        }
        let mut rooms = self.rooms.lock().expect("rooms lock poisoned");
        let mut next = rooms.clone();
        if let Some(room) = next.get_mut(id)
            && room.merge(records)
        {
            self.commit_rooms(&mut rooms, next)?;
        }
        Ok(())
    }
}
impl Room {
    fn replica(id: String, host: HiveHostId) -> Self {
        Self {
            host,
            records: vec![],
            id,
            title: String::new(),
            cwd: Default::default(),
            seats: BTreeMap::new(),
            messages: vec![],
            tasks: BTreeMap::new(),
            halt: dsh_types::HaltGeneration(0),
            paused: false,
            archived: false,
            files: BTreeMap::new(),
            actors: Default::default(),
            budget: crate::peers::AskRoot::room(),
            admission: Default::default(),
            opening: Default::default(),
            invalidate: Default::default(),
        }
    }
    fn merge(&mut self, records: Vec<Record>) -> bool {
        if self.deleted() {
            return false;
        }
        let mut log = dsh_protocol::room_log::Room::new(self.host.clone());
        for record in &self.records {
            log.know(record.clone());
        }
        let mut changed = false;
        for record in records {
            let pause = record.body.get("paused") == Some(&Value::Bool(true));
            if log.know(record) {
                changed = true;
                if pause {
                    self.halt.0 += 1;
                }
            }
        }
        if !changed {
            return false;
        }
        if log.deleted() {
            self.records = log.all().into_iter().cloned().collect();
            self.retain_tombstone();
            return true;
        }
        log.compact(CHAT_HISTORY_LIMIT);
        if let Some(open) = log.about() {
            self.title = crate::s(open, "title").into();
            if self.cwd.as_os_str().is_empty() {
                self.cwd = crate::s(open, "cwd").into();
            }
        }
        // Arrival determines which pauses are new. Log order determines the final state.
        let records = log.all();
        if let Some(paused) = records
            .iter()
            .rev()
            .find_map(|r| r.body.get("paused")?.as_bool())
        {
            self.paused = paused;
        }
        let previous: BTreeMap<_, _> = self
            .seats
            .keys()
            .map(|id| (id.clone(), self.reset_id(id)))
            .collect();
        let mut local = std::mem::take(&mut self.seats);
        self.records = records.into_iter().cloned().collect();
        self.messages=self.records.iter().filter_map(|r|r.body.get("say").map(|text|json!({"text":text,"from":r.body.get("by"),"time":r.time,"files":r.body.get("files"),"to":r.body.get("to")}))).collect();
        for mut seat in log.seats() {
            if super::codex_seat(crate::s(&seat, "agent"))
                && let Ok(mode) = crate::drivers::codex::mode_id(crate::s(&seat, "mode"))
            {
                seat["mode"] = mode.to_owned().into();
            }
            // The live-session binding is local state, never a replicated seat field.
            let id = crate::s(&seat, "id").to_owned();
            let keep = previous.get(&id) == Some(&self.reset_id(&id));
            let old = local.remove(&id).filter(|_| keep);
            if let Some(fields) = seat.as_object_mut() {
                for field in ["key", "handle"] {
                    fields.remove(field);
                    if let Some(v) = old.as_ref().and_then(|o| o.get(field)) {
                        fields.insert(field.into(), v.clone());
                    }
                }
            }
            if !keep {
                self.actors.remove(&id);
            }
            self.seats.insert(id, seat);
        }
        self.actors.retain(|id, _| self.seats.contains_key(id));
        for mut t in log.board() {
            let id = crate::s(&t, "id").to_owned();
            let old = self.tasks.get(&id);
            if old.is_some_and(|v| v["rev"] == t["rev"]) {
                continue;
            }
            t["revision"] = (old.and_then(|v| v["revision"].as_u64()).unwrap_or(0) + 1).into();
            if t["state"] == "open" {
                t["state"] = "free".into();
            }
            if let Some(result) = t.get("result").cloned() {
                t["done"] = result;
            }
            self.tasks.insert(id, t);
        }
        true
    }
}
impl super::RoomsCoordinator {
    pub fn merge_talk(&self, entries: impl Iterator<Item = Value>) -> io::Result<()> {
        let mut talk = self.talk.lock().expect("talk lock poisoned");
        let mut next = talk.clone();
        for row in entries {
            if !next.contains(&row) {
                next.push(row);
            }
        }
        next.sort_by_key(|r| r["time"].as_u64());
        next.drain(..next.len().saturating_sub(500));
        if next != *talk {
            crate::files::save(
                &self.file.with_file_name("talk.json"),
                &serde_json::to_vec(&next)?,
            )?;
            *talk = next;
            self.changed.send_modify(|v| *v += 1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compacted_records_are_deleted_from_persistent_tables()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut coordinator = super::super::RoomsCoordinator::new(dir.path())?;
        let store = dsh_storage::CoreStore::open_dir(dir.path())?;
        coordinator.store = Some(store);
        let mut room = Room::replica("room".into(), HiveHostId("a".into()));
        for i in 0..501 {
            room.records.push(Record {
                id: i.to_string(),
                at: (i + 1, HiveHostId("a".into())),
                time: i,
                body: serde_json::from_value(json!({"say":i.to_string()}))?,
            });
            room.messages.push(json!({"text":i.to_string()}));
        }
        let mut next = BTreeMap::new();
        next.insert("room".into(), room);
        coordinator.persist(&BTreeMap::new(), &next)?;
        let old = next.clone();
        next.get_mut("room").ok_or("room")?.compact_chat();
        coordinator.persist(&old, &next)?;
        let store = coordinator.store.as_ref().ok_or("store")?;
        assert_eq!(store.rows(Table::RoomRecords)?.len(), 500);
        assert_eq!(store.rows(Table::RoomOrder)?.len(), 500);
        Ok(())
    }
    #[test]
    fn restore_compacts_snapshot_and_indexes_together() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut room = Room::replica("room".into(), HiveHostId("a".into()));
        room.files
            .insert("file-1".into(), json!({"data":"fixture"}));
        room.append(json!({"say":"file","files":[{"id":"file-1"}]}));
        room.messages
            .push(json!({"text":"file","files":[{"id":"file-1"}]}));
        for i in 0..502 {
            room.append(json!({"say":i.to_string()}));
            room.messages.push(json!({"text":i.to_string()}));
        }
        {
            let mut writer = super::super::RoomsCoordinator::new(dir.path())?;
            writer.store = Some(CoreStore::open_dir(dir.path())?);
            writer.persist(&BTreeMap::new(), &BTreeMap::from([("room".into(), room)]))?;
        }
        let mut reader = super::super::RoomsCoordinator::new(dir.path())?;
        reader.restore(CoreStore::open_dir(dir.path())?)?;
        let store = reader.store.as_ref().ok_or("store")?;
        let state = store.get(Table::Rooms, "room")?.ok_or("snapshot")?;
        let snapshot = &state["desktop"];
        let records = snapshot["records"].as_array().ok_or("records")?;
        assert_eq!(records.len(), CHAT_HISTORY_LIMIT + 1);
        assert_eq!(
            snapshot["messages"].as_array().ok_or("messages")?.len(),
            records.len()
        );
        assert_eq!(snapshot["messages"][1]["text"], "2");
        assert_eq!(snapshot["files"]["file-1"]["data"], "fixture");
        assert_eq!(records[0]["files"][0]["id"], "file-1");
        let indexed: BTreeMap<_, _> = store.rows(Table::RoomRecords)?.into_iter().collect();
        let order = store.rows(Table::RoomOrder)?;
        assert_eq!(indexed.len(), records.len());
        assert_eq!(order.len(), records.len());
        for ((_, id), record) in order.iter().zip(records) {
            assert_eq!(id, &record["id"]);
            assert_eq!(
                indexed.get(&format!("room/{}", id.as_str().ok_or("record id")?)),
                Some(record)
            );
        }
        Ok(())
    }
    #[test]
    fn active_room_bounds_chat_and_preserves_start_across_merge() {
        let mut room = Room::replica("room".into(), HiveHostId("a".into()));
        for i in 0..505 {
            room.messages.push(json!({
                "text":i.to_string(),
                "files":if matches!(i, 1 | 504) {json!([{"id":format!("file-{i}")}])} else {json!([])},
            }));
            room.files.insert(format!("file-{i}"), json!({"data":i}));
        }
        room.updates(None);
        assert_eq!(room.messages.len(), CHAT_HISTORY_LIMIT + 3);
        assert_eq!(room.messages[0]["text"], "0");
        assert_eq!(room.messages[1]["files"][0]["id"], "file-1");
        assert_eq!(room.messages[2]["text"], "4");
        assert!(room.records.iter().any(
            |r| r.body.get("say") == Some(&json!("1")) && r.body["files"][0]["id"] == "file-1"
        ));
        assert_eq!(
            room.messages.last().map(|m| m["files"][0]["id"].as_str()),
            Some(Some("file-504"))
        );
        assert_eq!(room.files["file-1"], json!({"data":1}));
        assert!(room.files.contains_key("file-504"));
        let old = room.clone();
        room.messages.push(json!({"text":"last"}));
        room.updates(Some(&old));
        assert_eq!(
            room.records.iter().filter(|r| r.plain_chat()).count(),
            CHAT_HISTORY_LIMIT
        );
        let mut replica = Room::replica("room".into(), HiveHostId("b".into()));
        assert!(replica.merge(old.records));
        assert!(replica.merge(room.records));
        assert_eq!(replica.messages.len(), CHAT_HISTORY_LIMIT + 3);
        assert_eq!(replica.messages[0]["text"], "0");
        assert_eq!(replica.messages[1]["files"][0]["id"], "file-1");
        assert_eq!(replica.messages[2]["text"], "5");
        assert_eq!(
            replica.messages.last().map(|m| m["text"].as_str()),
            Some(Some("last"))
        );
    }
}
