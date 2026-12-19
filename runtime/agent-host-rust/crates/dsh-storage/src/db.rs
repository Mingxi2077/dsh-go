use crate::{RecoveryState, migration};
use redb::{Database, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Database(#[from] redb::Error),
    #[error("{0}: {1}")]
    LegacyIo(PathBuf, io::Error),
    #[error("invalid storage: {0}")]
    Invalid(String),
    #[error("unsafe JSON integer: {0}")]
    UnsafeInteger(u64),
    #[error("storage worker stopped")]
    Stopped,
}
pub type Result<T> = std::result::Result<T, StorageError>;
pub(crate) fn db_err(e: impl Into<redb::Error>) -> StorageError {
    StorageError::Database(e.into())
}
impl From<serde_json::Error> for StorageError {
    fn from(e: serde_json::Error) -> Self {
        Self::Invalid(e.to_string())
    }
}
macro_rules! tables {
    ($($variant:ident => $name:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Table { $($variant),* }
        impl Table {
            pub const ALL: &[Self] = &[$(Self::$variant),*];
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),* }
            }
            fn def(self) -> TableDefinition<'static, &'static str, &'static [u8]> {
                TableDefinition::new(self.name())
            }
        }
    };
}
tables! {
   Meta => "meta",
   Devices => "devices",
   Settings => "settings",
   Rooms => "rooms",
   RoomRecords => "room_records",
   RoomOrder => "room_order",
   RoomBindings => "room_bindings",
   RoomTold => "room_told",
   FeedMeta => "feed_meta",
   FeedEntries => "feed_entries",
   Inbox => "inbox",
   Outbox => "outbox",
   Attachments => "attachments",
   CustomAgents => "custom_agents",
   ChannelRegistry => "channel_registry",
   PeerDefaults => "peer_defaults",
   PendingFileDeletes => "pending_file_deletes",
}

#[derive(Clone)]
pub enum Write {
    Put(Table, String, Value),
    Delete(Table, String),
}
#[derive(Clone, Default)]
pub struct Mutation {
    pub writes: Vec<Write>,
    pub events: Vec<Value>,
    pub effects: Vec<Value>,
}
impl Mutation {
    pub fn put(&mut self, t: Table, k: impl Into<String>, v: Value) {
        self.writes.push(Write::Put(t, k.into(), v))
    }
    pub fn delete(&mut self, t: Table, k: impl Into<String>) {
        self.writes.push(Write::Delete(t, k.into()))
    }
}
#[must_use]
pub struct Committed {
    pub events: Vec<Value>,
    pub effects: Vec<Value>,
}
fn check(v: &Value) -> Result<()> {
    match v {
        Value::Array(a) => a.iter().try_for_each(check),
        Value::Object(m) => m.values().try_for_each(check),
        Value::Number(n) => match n.as_u64() {
            Some(i) if i > MAX_SAFE_INTEGER => Err(StorageError::UnsafeInteger(i)),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

pub(crate) struct Worker {
    pub db: Database,
    pub root: PathBuf,
}
impl Worker {
    pub fn apply(&self, m: Mutation, initialize: bool) -> Result<Committed> {
        for v in m.events.iter().chain(&m.effects) {
            check(v)?;
        }
        let tx = self.db.begin_write().map_err(db_err)?;
        if initialize {
            for t in Table::ALL {
                tx.open_table(t.def()).map_err(db_err)?;
            }
        }
        for w in m.writes {
            match w {
                Write::Put(t, k, v) => {
                    check(&v)?;
                    let bytes = serde_json::to_vec(&v)?;
                    tx.open_table(t.def())
                        .map_err(db_err)?
                        .insert(k.as_str(), bytes.as_slice())
                        .map_err(db_err)?;
                }
                Write::Delete(t, k) => {
                    tx.open_table(t.def())
                        .map_err(db_err)?
                        .remove(k.as_str())
                        .map_err(db_err)?;
                }
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(Committed {
            events: m.events,
            effects: m.effects,
        })
    }
    pub fn read(&self) -> Result<ReadTransaction> {
        self.db.begin_read().map_err(db_err)
    }
    pub fn rows(&self, t: Table) -> Result<Vec<(String, Value)>> {
        rows(&self.read()?, t)
    }
    pub fn get(&self, t: Table, k: &str) -> Result<Option<Value>> {
        let tx = self.read()?;
        let table = tx.open_table(t.def()).map_err(db_err)?;
        table
            .get(k)
            .map_err(db_err)?
            .map(|bytes| Ok(serde_json::from_slice(bytes.value())?))
            .transpose()
    }
    fn init(&self) -> Result<()> {
        let tx = self.read()?;
        if tx.list_tables().map_err(db_err)?.next().is_none() {
            let _ = self.apply(migration::load(&self.root)?, true)?;
        } else {
            for t in Table::ALL {
                tx.open_table(t.def()).map_err(db_err)?;
            }
            if self.get(Table::Meta, "migrated_from_v1")? != Some(Value::Bool(true)) {
                return Err(StorageError::Invalid("missing migration marker".into()));
            }
        }
        Ok(())
    }
}
pub(crate) fn rows(tx: &ReadTransaction, t: Table) -> Result<Vec<(String, Value)>> {
    let table = tx.open_table(t.def()).map_err(db_err)?;
    table
        .iter()
        .map_err(db_err)?
        .map(|row| {
            let (k, v) = row.map_err(db_err)?;
            Ok((k.value().to_owned(), serde_json::from_slice(v.value())?))
        })
        .collect()
}

type Job = Box<dyn FnOnce(&Worker) + Send>;
pub struct CoreStore {
    queue: Option<mpsc::Sender<Job>>,
    thread: Option<thread::JoinHandle<()>>,
}
pub type RedbStore = CoreStore;
impl CoreStore {
    pub fn open_default() -> Result<Self> {
        Self::open_dir(
            &std::env::home_dir()
                .ok_or_else(|| io::Error::other("no home directory"))?
                .join(".dsh-go/agents"),
        )
    }
    pub fn open_dir(root: &Path) -> Result<Self> {
        Self::open(&root.join("core.redb"))
    }
    pub fn open(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let root = path
            .parent()
            .ok_or_else(|| io::Error::other("expected database path"))?;
        fs::create_dir_all(root)?;
        let db = if path.try_exists()? {
            if fs::metadata(&path)?.len() == 0 {
                return Err(StorageError::Invalid("empty database".into()));
            }
            Database::open(&path)
        } else {
            Database::create(&path)
        }
        .map_err(db_err)?;
        Self::start(db, root.to_owned())
    }
    fn start(db: Database, root: PathBuf) -> Result<Self> {
        let (queue, rx) = mpsc::channel::<Job>();
        let thread = thread::Builder::new()
            .name("dsh-storage".into())
            .spawn(move || {
                let w = Worker { db, root };
                for job in rx {
                    job(&w)
                }
            })?;
        let store = Self {
            queue: Some(queue),
            thread: Some(thread),
        };
        store.run(Worker::init)?;
        Ok(store)
    }
    pub(crate) fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Worker) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.queue
            .as_ref()
            .ok_or(StorageError::Stopped)?
            .send(Box::new(move |w| {
                let _ = tx.send(job(w));
            }))
            .map_err(|_| StorageError::Stopped)?;
        rx.recv().map_err(|_| StorageError::Stopped)?
    }
    pub fn get(&self, t: Table, key: &str) -> Result<Option<Value>> {
        let k = key.to_owned();
        self.run(move |w| w.get(t, &k))
    }
    pub fn rows(&self, t: Table) -> Result<Vec<(String, Value)>> {
        self.run(move |w| w.rows(t))
    }
    /// Events and effects are released together, only after durable commit.
    pub fn commit(&self, m: Mutation) -> Result<Committed> {
        for change in &m.writes {
            let (Write::Put(t, k, _) | Write::Delete(t, k)) = change;
            if *t == Table::PendingFileDeletes || (*t == Table::Meta && k == "migrated_from_v1") {
                return Err(StorageError::Invalid("internal storage key".into()));
            }
        }
        self.run(move |w| w.apply(m, false))
    }
    pub fn inspect(root: &Path) -> RecoveryState {
        match Self::open_dir(root) {
            Ok(s) => s.recover(),
            Err(e) => e.into(),
        }
    }
}
impl Drop for CoreStore {
    fn drop(&mut self) {
        self.queue.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use redb::{StorageBackend, backends::InMemoryBackend};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    #[derive(Debug)]
    struct FailSync {
        inner: InMemoryBackend,
        fail: Arc<AtomicBool>,
    }
    impl StorageBackend for FailSync {
        fn len(&self) -> io::Result<u64> {
            self.inner.len()
        }
        fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
            self.inner.read(offset, out)
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.inner.set_len(len)
        }
        fn sync_data(&self) -> io::Result<()> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "fixture disk full",
                ));
            }
            self.inner.sync_data()
        }
        fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
            self.inner.write(offset, data)
        }
    }
    #[test]
    fn failed_redb_commit_never_publishes_or_unlinks() {
        for expire in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let dir = root.join("rooms/x/files");
            fs::create_dir_all(&dir).unwrap();
            let file = dir.join("f-data");
            fs::write(&file, b"safe").unwrap();
            let fail = Arc::new(AtomicBool::new(false));
            let db = Database::builder()
                .create_with_backend(FailSync {
                    inner: InMemoryBackend::new(),
                    fail: fail.clone(),
                })
                .unwrap();
            let store = CoreStore::start(db, root.into()).unwrap();
            let mut m = Mutation::default();
            m.put(Table::Rooms, "x", serde_json::json!({}));
            let _ = store.commit(m).unwrap();
            fail.store(true, Ordering::SeqCst);
            let result = if expire {
                store.expire_rooms(&["x"]).map(|_| ())
            } else {
                let mut m = Mutation::default();
                m.put(Table::Settings, "test", Value::Bool(true));
                m.events.push(Value::Bool(true));
                m.effects.push(Value::Bool(true));
                store.commit(m).map(|_| ())
            };
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("fixture disk full")
            );
            assert!(file.exists());
        }
    }
}
