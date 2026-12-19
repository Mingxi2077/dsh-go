use super::*;
use crate::session::RoomReply;
type FailedTurn = (dsh_types::InstanceId, dsh_types::TurnToken);

impl Room {
    pub(super) fn recipients(
        &self,
        to: &str,
        text: &str,
        from: &str,
    ) -> Result<Vec<String>, ChannelError> {
        if to == "you" {
            return Ok(vec![]);
        }
        if !to.is_empty() {
            let seat = self.member(to).ok_or_else(|| bad("unknown seat"))?;
            return Ok(std::iter::once(seat).filter(|id| id != from).collect());
        }
        let mut targets = vec![];
        for (i, _) in text.match_indices('@') {
            if text[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || "_./-".contains(c)) {
                continue;
            }
            let tail = &text[i + 1..];
            let name = self
                .seats
                .iter()
                .flat_map(|(id, row)| [id.as_str(), s(row, "name")])
                .filter(|name| {
                    !name.is_empty()
                        && tail
                            .get(..name.len())
                            .is_some_and(|v| v.eq_ignore_ascii_case(name))
                        && (!name.is_ascii()
                            || !tail[name.len()..]
                                .starts_with(|c: char| c.is_alphanumeric() || "_/-".contains(c)))
                })
                .max_by_key(|name| name.len());
            if let Some(id) = name.and_then(|name| self.find_seat(&tail[..name.len()]))
                && id != from
                && !targets.contains(&id)
            {
                targets.push(id);
            }
        }
        if targets.is_empty() && from == "you" {
            targets.extend(self.seats.keys().cloned());
        }
        Ok(targets)
    }
}
impl RoomsCoordinator {
    pub(super) async fn deliver(hub: &Hub, w: Wake) -> Result<(), ChannelError> {
        Self::submit_wake(hub, w, true).await
    }
    async fn submit_wake(hub: &Hub, w: Wake, can_heal: bool) -> Result<(), ChannelError> {
        let (admission, serial) = {
            let rooms = hub.rooms.rooms.lock().map_err(crate::failed)?;
            let Some(room) = rooms.get(&w.room).filter(|r| r.check(&w.fence)) else {
                return Ok(());
            };
            (room.admission.clone(), room.opening.clone())
        };
        // A late pause wakes all waiters, but only older turns should give up their slot.
        let id = w.room.clone();
        let fence = w.fence.clone();
        let halt = async move {
            loop {
                let notified = {
                    let rooms = hub.rooms.rooms.lock().map_err(failed)?;
                    let Some(room) = rooms.get(&id).filter(|r| r.check(&fence)) else {
                        return Ok(());
                    };
                    room.invalidate.clone().notified_owned()
                };
                notified.await;
            }
        };
        // Serialize wakes, but let replication and mode changes proceed while waiting for capacity.
        tokio::pin!(halt);
        let _admission = tokio::select! {
            biased;
            result = &mut halt => return result,
            guard = admission.lock() => guard,
        };
        let bound = {
            let rooms = hub.rooms.rooms.lock().map_err(failed)?;
            let Some(room) = rooms.get(&w.room).filter(|r| r.check(&w.fence)) else {
                return Ok(());
            };
            if room.seats[&w.seat]["node"]
                .as_str()
                .is_some_and(|node| node != room.host.0)
            {
                return Ok(());
            }
            room.seats[&w.seat]["key"]
                .as_str()
                .filter(|key| hub.session(key).is_ok())
                .map(str::to_owned)
        };
        enum Seat {
            Bound(String),
            Cold(crate::hub::Slot),
        }
        let source = match bound {
            Some(key) => Seat::Bound(key),
            None => tokio::select! {
                biased;
                result = &mut halt => return result,
                slot = hub.slots.acquire(true) => Seat::Cold(slot?),
            },
        };
        let _serial = tokio::select! {
            biased;
            result = &mut halt => return result,
            guard = serial.lock() => guard,
        };
        let (seat, cwd, budget) = {
            let rooms = hub.rooms.rooms.lock().map_err(crate::failed)?;
            let Some(room) = rooms.get(&w.room).filter(|r| r.check(&w.fence)) else {
                return Ok(());
            };
            (
                room.seats[&w.seat].clone(),
                room.seats[&w.seat]["cwd"]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .map_or_else(|| room.cwd.clone(), PathBuf::from),
                room.budget.clone(),
            )
        };
        let mut reservation = budget.reserve(false)?;
        let (key, opened) = match source {
            Seat::Bound(key) => (key, false),
            Seat::Cold(permit) => {
                let mut request = json!({"backend":seat["agent"],"target":{"kind":"create","cwd":cwd},"mode":seat["mode"]});
                let handle = seat["handle"].as_str();
                if let Some((_, session)) = handle.and_then(|h| h.split_once('/')) {
                    request["target"] = json!({"kind":"resume","sessionId":session,"cwd":cwd});
                }
                tokio::select! {
                    biased;
                    result = halt => return result,
                    key = hub.open_reserved(request, permit) => match key {
                        Err(e) if can_heal && let Some(handle) = handle && dead_session(&e) => {
                            if !hub.rooms.clear_dead(&w, handle, None)? {
                                return Ok(());
                            }
                            let fresh = json!({"backend":seat["agent"],"target":{"kind":"create","cwd":cwd},"mode":seat["mode"]});
                            (hub.open(fresh, true).await?, true)
                        }
                        result => result?,
                    },
                }
            }
        };
        let actor = hub.session(&key)?;
        let mut rooms = hub.rooms.rooms.lock().map_err(crate::failed)?;
        let mut bind = || -> Result<bool, ChannelError> {
            let Some(room) = rooms.get(&w.room).filter(|r| r.check(&w.fence)) else {
                return Ok(false);
            };
            let row = &room.seats[&w.seat];
            if row["key"] != key || row["handle"] != key {
                let mut draft = rooms.clone();
                let row = draft
                    .get_mut(&w.room)
                    .and_then(|r| r.seats.get_mut(&w.seat))
                    .ok_or_else(missing)?;
                row["key"] = key.clone().into();
                row["handle"] = key.clone().into();
                hub.rooms.commit_rooms(&mut rooms, draft)?;
            }
            Ok(true)
        };
        let bound = bind();
        if !matches!(bound, Ok(true)) {
            drop(rooms);
            if opened {
                hub.discard_unbound(&key, &actor)?;
            }
            return bound.map(drop);
        }
        rooms
            .get_mut(&w.room)
            .ok_or_else(missing)?
            .actors
            .insert(w.seat.clone(), std::sync::Arc::downgrade(&actor));
        let mut actor = actor.lock().map_err(crate::failed)?;
        if actor.closed {
            return Ok(());
        }
        let (reply, answer) = tokio::sync::oneshot::channel();
        let turn = crate::session::RoomTurn {
            room: w.room.clone(),
            fence: w.fence.clone(),
            reply,
        };
        let receipt = actor.submit_turn(
            &json!({"placement":"followup","input":{"text":w.text,"clientMessageId":uid()}}),
            Some(turn),
            budget,
        )?;
        if receipt["accepted"] != true {
            return Err(failed(receipt));
        }
        reservation.deliver();
        Self::watch_reply(hub, w, key, answer, can_heal);
        Ok(())
    }
    fn clear_dead(
        &self,
        w: &Wake,
        key: &str,
        failed: Option<(&Hub, FailedTurn)>,
    ) -> Result<bool, ChannelError> {
        self.edit(|rooms| {
            let Some(r) = rooms.get_mut(&w.room).filter(|r| r.check(&w.fence)) else {
                return Ok(false);
            };
            let row = r.seats.get_mut(&w.seat).ok_or_else(missing)?;
            if row["handle"] != key {
                return Ok(false);
            }
            // Validate and retire under the same live/actor locks: a newer turn wins.
            if let Some((hub, turn)) = failed
                && (row["key"] != key || !hub.close_failed_turn(key, turn)?)
            {
                return Ok(false);
            }
            row["handle"] = Value::Null;
            row["key"] = Value::Null;
            r.actors.remove(&w.seat);
            Ok(true)
        })
    }
    fn watch_reply(
        hub: &Hub,
        w: Wake,
        key: String,
        answer: tokio::sync::oneshot::Receiver<RoomReply>,
        can_heal: bool,
    ) {
        let hub = std::sync::Arc::downgrade(&hub.0);
        tokio::spawn(async move {
            let Ok(reply) = answer.await else { return };
            let Some(hub) = hub.upgrade().map(Hub) else {
                return;
            };
            let text = match reply {
                RoomReply::Text(text) => text,
                RoomReply::DeadSession(instance, token) => {
                    if can_heal
                        && let Err(e) = Self::rebuild(&hub, w, &key, (instance, token)).await
                    {
                        eprintln!("room resume: {e}");
                    }
                    return;
                }
            };
            if text
                .trim_matches(|c: char| !c.is_alphanumeric())
                .eq_ignore_ascii_case("PASS")
            {
                return;
            }
            let result = hub.rooms.edit(|rooms| {
                if let Some(r) = rooms.get_mut(&w.room)
                    && r.check(&w.fence)
                    && r.seats[&w.seat]["key"] == key
                {
                    r.messages
                        .push(json!({"from":w.seat,"text":text,"to":"you","time":now()}));
                }
                Ok(())
            });
            if let Err(e) = result {
                eprintln!("room reply: {e}")
            }
        });
    }
    pub(super) async fn rebuild(
        hub: &Hub,
        w: Wake,
        key: &str,
        turn: FailedTurn,
    ) -> Result<(), ChannelError> {
        let _activity = hub.activity()?;
        if hub.rooms.clear_dead(&w, key, Some((hub, turn)))? {
            Self::submit_wake(hub, w, false).await?;
        }
        Ok(())
    }
}
