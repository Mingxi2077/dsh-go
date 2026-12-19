use super::*;

impl Room {
    pub(super) fn deleted(&self) -> bool {
        self.records
            .first()
            .is_some_and(|r| r.body.get("deleted") == Some(&Value::Bool(true)))
    }
    pub(super) fn delete(&mut self) {
        if !self.deleted() {
            self.append(json!({"deleted":true}));
            self.retain_tombstone();
        }
    }
    pub(super) fn retain_tombstone(&mut self) {
        self.pause();
        self.records
            .retain(|r| r.body.get("deleted") == Some(&Value::Bool(true)));
        self.records.truncate(1);
        self.title.clear();
        self.cwd.clear();
        self.messages.clear();
        self.files.clear();
        self.tasks.clear();
        self.seats.clear();
        self.actors.clear();
    }
    pub(super) fn reset_id(&self, id: &str) -> Option<String> {
        self.records
            .iter()
            .rev()
            .find(|r| {
                r.body
                    .get("seatRebind")
                    .is_some_and(|b| b["seat"] == id && b["reset"] == true)
            })
            .map(|r| r.id.clone())
    }
    pub(super) fn seat_fence(&self, id: &str) -> TurnFence {
        TurnFence {
            binding: Some((id.into(), self.reset_id(id))),
            ..self.turn_fence()
        }
    }
    pub(super) fn find_seat(&self, key: &str) -> Option<String> {
        let exact = key.trim();
        let clean = exact.split('@').next()?;
        for name in [exact, clean] {
            if name.is_empty() {
                return None;
            }
            if self.seats.contains_key(name) {
                return Some(name.into());
            }
            if let Some((id, _)) = self.seats.iter().find(|(_, v)| v["name"] == name) {
                return Some(id.clone());
            }
        }
        self.seats
            .iter()
            .find(|(_, v)| s(v, "name").eq_ignore_ascii_case(clean))
            .map(|(id, _)| id.clone())
    }
    fn rename(&mut self, id: &str, name: &str) -> Result<(), ChannelError> {
        let name = name.trim();
        if name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(failed(
                "name must not contain newlines or control characters",
            ));
        }
        if name.contains('@') {
            return Err(failed("name must not contain @"));
        }
        if name.encode_utf16().count() > 40 {
            return Err(failed("name must be 40 characters or fewer"));
        }
        if s(&self.seats[id], "name") == name {
            return Ok(());
        }
        if !name.is_empty()
            && self.seats.iter().any(|(key, v)| {
                key != id
                    && (key.eq_ignore_ascii_case(name) || s(v, "name").eq_ignore_ascii_case(name))
            })
        {
            return Err(failed(format!(
                "name \"{name}\" is already used in this room"
            )));
        }
        if let Some(seat) = self.seats.get_mut(id) {
            seat["name"] = name.into();
        }
        self.append(json!({"seatRebind":{"seat":id,"name":name}}));
        Ok(())
    }
    fn remove_seat(&mut self, id: &str) {
        let each = self
            .records
            .iter()
            .any(|r| r.body.get("open").is_some_and(|o| o["each"] == true));
        for task in self
            .tasks
            .values_mut()
            .filter(|t| t["who"] == id && t["state"] != "done")
        {
            task["revision"] = (task["revision"].as_u64().unwrap_or_default() + 1).into();
            if each {
                task["state"] = "done".into();
                task["done"] = "member removed".into();
            } else {
                task["state"] = "free".into();
                task["who"] = Value::Null;
                task["why"] = "member removed".into();
                task["question"] = Value::Null;
                task["options"] = json!([]);
                task["answer"] = Value::Null;
            }
        }
        self.actors.remove(id);
        self.seats.remove(id);
        self.append(json!({"seatRemove":{"seat":id}}));
    }
    fn rebind(&mut self, hub: &Hub, id: &str, m: &Value) -> Result<(), ChannelError> {
        let mut change = json!({"seat":id,"reset":true});
        let mut row = self.seats[id].clone();
        let field = |k, n| {
            m[k].as_str()
                .filter(|s| s.encode_utf16().count() <= n)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(agent) = field("agent", 128) {
            let label = hub
                .catalog
                .lock()
                .map_err(failed)?
                .label(agent)
                .ok_or_else(|| {
                    failed(format!(
                        "there is no {agent}; pick an agent that can be reached"
                    ))
                })?;
            change["agent"] = agent.into();
            change["node"] = json!(self.host);
            change["label"] = label;
        }
        if field("cwd", 4096).is_some() {
            change["cwd"] = crate::commands::folder(m)?.to_string_lossy().trim().into();
        }
        if let Some(mode) = field("mode", 128) {
            change["mode"] = mode.into();
        }
        for k in ["agent", "node", "label", "cwd", "mode"] {
            if let Some(v) = change.get(k) {
                row[k] = v.clone()
            }
        }
        let session = field("session", 1024);
        if let Some(handle) = session {
            if row["node"].as_str().is_some_and(|node| node != self.host.0) {
                return Err(failed("session handle can only be bound on the seat host"));
            }
            let agent = s(&row, "agent");
            if !handle
                .strip_prefix(&format!("{agent}/"))
                .is_some_and(|v| !v.trim().is_empty())
            {
                return Err(failed(format!(
                    "session {handle} does not belong to {agent}"
                )));
            }
        }
        row["key"] = json!(session.filter(|key| hub.session(key).is_ok()));
        row["handle"] = json!(session);
        self.actors.remove(id);
        self.seats.insert(id.into(), row);
        self.append(json!({"seatRebind":change}));
        Ok(())
    }
}
impl RoomsCoordinator {
    pub(crate) async fn membership(&self, hub: &Hub, op: AgentOp, m: &Value) -> Reply {
        let id = s(m, "room");
        let unknown = || failed(format!("there is no room/{id}"));
        let serial = self
            .rooms
            .lock()
            .map_err(failed)?
            .get(id)
            .ok_or_else(unknown)?
            .opening
            .clone();
        let _guard = serial.lock().await;
        self.edit(|rooms| {
            let room = rooms.get_mut(id).ok_or_else(unknown)?;
            if op == AgentOp::RoomDelete {
                room.delete();
                return Ok(json!({}));
            }
            if room.deleted() {
                return Err(unknown());
            }
            let seat = s(m, "seat");
            let key = room
                .find_seat(seat)
                .ok_or_else(|| failed(format!("there is no {seat} in this room")))?;
            match op {
                AgentOp::RoomSeatRemove => room.remove_seat(&key),
                AgentOp::RoomSeatRename => room.rename(&key, s(m, "name"))?,
                AgentOp::RoomSeatRebind => room.rebind(hub, &key, m)?,
                _ => unreachable!(),
            }
            Ok(json!({}))
        })
    }
    pub fn forget_session(&self, key: &str) -> Result<usize, ChannelError> {
        let mut rooms = self.rooms.lock().map_err(failed)?;
        let mut draft = rooms.clone();
        let mut count = 0;
        for room in draft.values_mut() {
            for (id, seat) in &mut room.seats {
                if seat["key"] == key || seat["handle"] == key {
                    seat["key"] = Value::Null;
                    seat["handle"] = Value::Null;
                    room.actors.remove(id);
                    count += 1;
                }
            }
        }
        if count > 0 {
            self.commit_rooms(&mut rooms, draft)?;
        }
        Ok(count)
    }
}
