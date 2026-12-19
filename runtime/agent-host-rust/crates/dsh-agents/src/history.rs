use crate::session::SessionActor;
use redb::Database;
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use serde_json::Value;
use std::{collections::BTreeMap, io, path::Path};

const INDEX: TableDefinition<&str, &[u8]> = TableDefinition::new("sessions");
const EVENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("events");

pub(super) struct History(Database);
impl History {
    pub fn open(root: &Path) -> io::Result<(Self, u64)> {
        let db = Database::create(root.join("agent-history.redb")).map_err(io::Error::other)?;
        let tx = db.begin_write().map_err(io::Error::other)?;
        tx.open_table(INDEX).map_err(io::Error::other)?;
        tx.open_table(EVENTS).map_err(io::Error::other)?;
        tx.commit().map_err(io::Error::other)?;
        let history = Self(db);
        let mut next = 1;
        for row in history.list()?.values() {
            let n = crate::s(row, "instanceId")
                .parse::<u64>()
                .map_err(io::Error::other)?;
            next = next.max(
                n.checked_add(1)
                    .ok_or_else(|| io::Error::other("session instance ID exhausted"))?,
            );
        }
        Ok((history, next))
    }
    pub fn save(&self, actor: &SessionActor) -> io::Result<()> {
        let tx = self.0.begin_write().map_err(io::Error::other)?;
        let key = actor.key.as_str();
        tx.open_table(INDEX)
            .map_err(io::Error::other)?
            .insert(key, serde_json::to_vec(&actor.describe())?.as_slice())
            .map_err(io::Error::other)?;
        tx.open_table(EVENTS)
            .map_err(io::Error::other)?
            .insert(key, serde_json::to_vec(&actor.log)?.as_slice())
            .map_err(io::Error::other)?;
        tx.commit().map_err(io::Error::other)
    }
    pub fn list(&self) -> io::Result<BTreeMap<String, Value>> {
        let tx = self.0.begin_read().map_err(io::Error::other)?;
        let table = tx.open_table(INDEX).map_err(io::Error::other)?;
        let mut result = BTreeMap::new();
        for entry in table.iter().map_err(io::Error::other)? {
            let (key, value) = entry.map_err(io::Error::other)?;
            result.insert(key.value().into(), serde_json::from_slice(value.value())?);
        }
        Ok(result)
    }
    pub fn get(&self, key: &str) -> io::Result<Option<Value>> {
        let tx = self.0.begin_read().map_err(io::Error::other)?;
        let index = tx.open_table(INDEX).map_err(io::Error::other)?;
        let Some(row) = index.get(key).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let mut view: Value = serde_json::from_slice(row.value())?;
        let table = tx.open_table(EVENTS).map_err(io::Error::other)?;
        let events = table
            .get(key)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("missing session events"))?;
        view["events"] = serde_json::from_slice(events.value())?;
        Ok(Some(view))
    }
}
