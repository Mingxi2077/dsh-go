use crate::{Table::*, *};
use dsh_types::HiveHostId;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub enum RecoveryState {
    Ready(RecoveredSummary),
    Unavailable(StorageError),
    Corrupted(CorruptionReport),
}
#[derive(Debug)]
pub struct RecoveredSummary {
    pub host: HiveHostId,
    pub rooms: HashSet<String>,
    pub pending_deletes: usize,
}
#[derive(Debug)]
pub struct CorruptionReport {
    pub reason: String,
}
impl From<StorageError> for RecoveryState {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::Invalid(_)
            | StorageError::UnsafeInteger(_)
            | StorageError::Database(
                redb::Error::Corrupted(_) | redb::Error::TableDoesNotExist(_),
            ) => Self::Corrupted(CorruptionReport {
                reason: e.to_string(),
            }),
            _ => Self::Unavailable(e),
        }
    }
}

pub(crate) fn validate_component(s: &str) -> Result<()> {
    if s.is_empty() || s.ends_with([' ', '.']) || s.contains(['/', '\\', ':', '\0']) {
        return Err(StorageError::Invalid("unsafe path component".into()));
    }
    Ok(())
}
pub(crate) fn split(k: &str) -> Result<(&str, &str)> {
    let (room, id) = k
        .split_once('/')
        .ok_or_else(|| StorageError::Invalid("missing room prefix".into()))?;
    validate_component(room)?;
    Ok((room, id))
}
pub(crate) fn attachment_name(f: &Value) -> Result<String> {
    let field = |key: &str| {
        f[key]
            .as_str()
            .ok_or_else(|| StorageError::Invalid("invalid attachment".into()))
    };
    let name = format!("{}-{}", field("id")?, field("name")?);
    validate_component(&name)?;
    Ok(name)
}
pub(crate) fn safe_directory(p: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(p) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(StorageError::Invalid(format!(
                "reparse point {}",
                p.display()
            )));
        }
    }
    if !meta.is_dir() {
        return Err(StorageError::Invalid(format!(
            "not a directory: {}",
            p.display()
        )));
    }
    Ok(())
}
pub(crate) fn files_dir(root: &Path, room: &str) -> Result<PathBuf> {
    validate_component(room)?;
    let mut dir = root.to_owned();
    for c in ["rooms", room, "files"] {
        dir.push(c);
        safe_directory(&dir)?;
    }
    Ok(dir)
}
const GROUP_TABLES: [Table; 5] = [RoomRecords, RoomOrder, RoomBindings, RoomTold, Attachments];
impl Worker {
    pub(crate) fn summary(&self) -> Result<RecoveredSummary> {
        let id = self
            .get(Meta, "hive_host_id")?
            .ok_or_else(|| StorageError::Invalid("missing hive host".into()))?;
        let host: HiveHostId = serde_json::from_value(id)?;
        if host.0.is_empty() {
            return Err(StorageError::Invalid("empty hive host".into()));
        }
        let mut rooms = HashSet::new();
        for (k, v) in self.rows(Rooms)? {
            validate_component(&k)?;
            if !v.is_object() {
                return Err(StorageError::Invalid("invalid room".into()));
            }
            rooms.insert(k);
        }
        for t in GROUP_TABLES {
            for (k, v) in self.rows(t)? {
                let (r, _) = split(&k)?;
                if !rooms.contains(r) {
                    return Err(StorageError::Invalid(format!("orphan {} row", t.name())));
                }
                if t == Attachments {
                    attachment_name(&v)?;
                }
            }
        }
        let pending = self.rows(PendingFileDeletes)?;
        for (k, v) in &pending {
            let (_, name) = split(k)?;
            validate_component(name)?;
            if v != true {
                return Err(StorageError::Invalid("invalid pending deletion".into()));
            }
        }
        Ok(RecoveredSummary {
            host,
            rooms,
            pending_deletes: pending.len(),
        })
    }
    fn collect(&self) -> Result<usize> {
        let ready = self.summary()?;
        let mut done = Mutation::default();
        let mut failure = None;
        for (k, _) in self.rows(PendingFileDeletes)? {
            let (r, name) = split(&k)?;
            validate_component(name)?;
            // A recreated room owns its namespace again, even if a previous unlink failed.
            if !ready.rooms.iter().any(|id| id.eq_ignore_ascii_case(r)) {
                let path = files_dir(&self.root, r)?.join(name);
                if let Err(e) = fs::remove_file(path)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    failure = Some(e);
                    continue;
                }
            }
            done.delete(PendingFileDeletes, k);
        }
        let n = done.writes.len();
        if n > 0 {
            let _ = self.apply(done, false)?;
        }
        if let Some(e) = failure {
            return Err(e.into());
        }
        Ok(n)
    }
}
impl CoreStore {
    pub fn recover(&self) -> RecoveryState {
        match self.run(Worker::summary) {
            Ok(v) => RecoveryState::Ready(v),
            Err(e) => e.into(),
        }
    }
    /// Caller supplies expired IDs. Discovery, commit and unlink share the writer queue.
    pub fn expire_rooms(&self, ids: &[&str]) -> Result<usize> {
        let ids: HashSet<_> = ids.iter().map(|s| s.to_string()).collect();
        self.run(move |w| {
            let ready = w.summary()?;
            let mut m = Mutation::default();
            for r in ids.intersection(&ready.rooms) {
                let dir = files_dir(&w.root, r)?;
                if dir.try_exists()? {
                    for entry in fs::read_dir(dir)? {
                        let e = entry?;
                        if e.file_type()?.is_file() {
                            let name = e.file_name().into_string().map_err(|_| {
                                StorageError::Invalid("non UTF-8 attachment".into())
                            })?;
                            validate_component(&name)?;
                            m.put(PendingFileDeletes, format!("{r}/{name}"), json!(true));
                        }
                    }
                }
                m.delete(Rooms, r);
            }
            for t in GROUP_TABLES {
                for (k, _) in w.rows(t)? {
                    if ids.contains(split(&k)?.0) {
                        m.delete(t, k);
                    }
                }
            }
            let _ = w.apply(m, false)?;
            w.collect()
        })
    }
    pub fn retry_pending_deletes(&self) -> Result<usize> {
        self.run(Worker::collect)
    }
}
