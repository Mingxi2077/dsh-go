use crate::Result;
use dsh_agents::Hub;
use dsh_protocol::{
    hive::{Event, HiveBatch, HiveLink, HiveNode, allowed_feed},
    wire::WireStream,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::sync::{mpsc, oneshot};

const PEER_QUEUE_BYTES: usize = 8 * 1024 * 1024;
struct PeerWriter {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    // Dropping the route cancels both halves, including a write blocked on Wire credit.
    _cancel: oneshot::Sender<()>,
}
impl PeerWriter {
    fn enqueue(&self, batch: Vec<u8>, limit: usize) -> bool {
        // Only State::pump can add bytes, under the routing lock. The consumer only subtracts.
        if self.queued.load(Relaxed) + batch.len() > limit {
            return false;
        }
        self.queued.fetch_add(batch.len(), Relaxed);
        self.tx.send(batch).is_ok()
    }
}

// All wires share one routing table and one boot identity. Never hold it during socket I/O.
#[derive(Clone)]
pub struct Hive(Arc<Mutex<State>>);
struct State {
    hub: Hub,
    node: HiveNode,
    queue_limit: usize,
    writers: HashMap<String, PeerWriter>,
    subscriptions: HashMap<String, u64>,
    published: HashMap<String, HashSet<String>>,
    cards: HashMap<String, Value>,
    talk: Vec<Value>,
    room_records: mpsc::UnboundedSender<(String, Vec<dsh_protocol::room_log::Record>)>,
}
impl Hive {
    pub fn start(hub: Hub) -> Self {
        let mut node = HiveNode::new(hub.node.clone());
        node.set_policy(|_, name| allowed_feed(name));
        let mut changes = hub.rooms.changes();
        let (room_records, mut incoming) = mpsc::unbounded_channel::<(String, Vec<_>)>();
        let room_hub = hub.clone();
        tokio::spawn(async move {
            while let Some((room, records)) = incoming.recv().await {
                if let Err(error) = room_hub
                    .rooms
                    .merge_records(&room_hub, &room, records)
                    .await
                {
                    eprintln!("hive room {room}: {error}");
                }
            }
        });
        let mut state = State {
            hub,
            node,
            queue_limit: PEER_QUEUE_BYTES,
            writers: HashMap::new(),
            subscriptions: HashMap::new(),
            published: HashMap::new(),
            cards: HashMap::new(),
            talk: vec![],
            room_records,
        };
        state.refresh();
        let hive = Self(Arc::new(Mutex::new(state)));
        let weak = Arc::downgrade(&hive.0);
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let Some(shared) = weak.upgrade() else { break };
                let mut state = shared.lock().expect("shared lock poisoned");
                state.refresh();
                if let Err(e) = state.pump() {
                    eprintln!("hive publish: {e}")
                }
            }
        });
        hive
    }
    pub async fn serve(&self, stream: WireStream) -> Result<()> {
        let id = self.0.lock().expect("hive lock poisoned").node.id.clone();
        let link = HiveLink::connect(stream, &id).await?;
        let peer = link.peer.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (cancel, cancelled) = oneshot::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let current = |w: &PeerWriter| Arc::ptr_eq(&w.queued, &queued);
        {
            let mut s = self.0.lock().expect("hive lock poisoned");
            s.writers.insert(
                peer.clone(),
                PeerWriter {
                    tx,
                    queued: queued.clone(),
                    _cancel: cancel,
                },
            );
            s.node.link(&peer);
            s.subscribe(format!("{peer}/hive"));
            s.subscribe(format!("{peer}/talk"));
            s.refresh();
            s.pump()?;
        }
        // Keep reading while write_all awaits credit. Cancelling and restarting
        // a partial write on each incoming frame would duplicate JSONL prefixes.
        let (mut reader, mut writer) = link.into_split();
        let read = async {
            loop {
                let frame = reader.read().await?;
                let mut s = self.0.lock().expect("hive lock poisoned");
                if !s.writers.get(&peer).is_some_and(current) {
                    break;
                }
                s.node.receive(&peer, frame)?;
                s.pump()?;
            }
            Ok(())
        };
        let write = async {
            while let Some(batch) = rx.recv().await {
                queued.fetch_sub(batch.len(), Relaxed);
                writer.write_batch(&batch).await?;
            }
            Ok(())
        };
        let result = tokio::select! {
            biased;
            _ = cancelled => Ok(()),
            result = read => result,
            result = write => result,
        };
        let mut s = self.0.lock().expect("hive lock poisoned");
        if s.writers.get(&peer).is_some_and(current) {
            s.writers.remove(&peer);
            s.node.disconnect(&peer);
            s.pump()?;
        }
        result
    }
}
impl State {
    fn subscribe(&mut self, name: String) {
        self.subscriptions
            .entry(name.clone())
            .or_insert_with(|| self.node.subscribe(&name, Default::default()));
    }
    fn refresh(&mut self) {
        let rooms = &self.hub.rooms;
        let cards = rooms.feed(&self.hub, "hive").expect("built-in hive feed");
        for row in cards {
            let key = row["room"].as_str().unwrap_or("");
            if self.cards.get(key) != Some(&row) {
                self.node
                    .put("hive", row.clone(), json!({"k":key,"x":key}), usize::MAX);
                self.cards.insert(key.into(), row.clone());
            }
            if key.is_empty() {
                continue;
            }
            let name = format!("t/{key}");
            let sent = self.published.entry(name.clone()).or_default();
            if let Some(records) = rooms.feed(&self.hub, &name) {
                let current: HashSet<String> = records
                    .iter()
                    .filter_map(|r| r["id"].as_str().map(str::to_owned))
                    .collect();
                let mut retired = sent.difference(&current);
                for r in records {
                    let Some(id) = r["id"].as_str() else { continue };
                    if !sent.contains(id) {
                        let mut notes = json!({"k":id});
                        if let Some(old) = retired.next() {
                            notes["x"] = json!(old);
                        }
                        self.node.put(&name, r, notes, usize::MAX);
                    }
                }
                *sent = current;
            }
        }
        let talk = rooms.feed(&self.hub, "talk").expect("built-in talk feed");
        let offset = (0..=self.talk.len().min(talk.len()))
            .rev()
            .find(|&i| self.talk.ends_with(&talk[..i]))
            .expect("an empty suffix always matches");
        let feed = self.node.own("talk", 500);
        for entry in &talk[offset..] {
            feed.append(entry.clone(), Value::Null);
        }
        self.talk = talk;
        for peer in self.writers.keys().cloned().collect::<Vec<_>>() {
            for name in self.published.keys().cloned().collect::<Vec<_>>() {
                self.subscribe(format!("{peer}/{name}"));
            }
        }
    }
    fn pump(&mut self) -> Result<()> {
        loop {
            let mut batch = HiveBatch::default();
            let events = self.node.drain_jsonl(&mut batch);
            let mut disconnected = false;
            for (peer, frames) in batch.into_peers() {
                if let Some(writer) = self.writers.get(&peer)
                    && !writer.enqueue(frames, self.queue_limit)
                {
                    self.writers.remove(&peer);
                    self.node.disconnect(&peer);
                    disconnected = true;
                }
            }
            // A disconnect can itself publish routing changes to surviving peers.
            if events.is_empty() && !disconnected {
                return Ok(());
            }
            for event in events {
                match event {
                    Event::Frame(..) => unreachable!("drain_jsonl batches all frames"),
                    Event::Entries { feed, entries, .. } => {
                        let (owner, name) = feed.split_once('/').expect("qualified hive feed");
                        if let Some(room) = name.strip_prefix("t/") {
                            let records = entries
                                .into_iter()
                                .map(|e| serde_json::from_value(e[1].clone()))
                                .collect::<serde_json::Result<_>>()?;
                            self.room_records.send((room.into(), records))?;
                        } else if name == "hive" {
                            for row in entries {
                                if let Some(room) = row[1]["room"].as_str() {
                                    self.subscribe(format!("{owner}/t/{room}"));
                                }
                            }
                        } else if name == "talk" {
                            self.hub
                                .rooms
                                .merge_talk(entries.into_iter().map(|r| r[1].clone()))?;
                        }
                    }
                    Event::Gone(name) => {
                        if let Some(id) = self.subscriptions.remove(&name) {
                            self.node.unsubscribe(id);
                        }
                    }
                    Event::Rival => return Err("duplicate hive identity".into()),
                    Event::Message(..) => (),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dsh_protocol::gateway::GatewayManager;
    use dsh_types::HiveNodeId;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn blocked_hive_writer_keeps_reading_and_preserves_frame_order() -> Result<()> {
        use dsh_protocol::wire::WINDOW;
        let root = tempfile::tempdir()?;
        let peers = Peers::new(&root).await?;
        let hive = Hive::start(Hub::simulation(root.path())?);
        let feed = {
            let mut state = hive.0.lock().unwrap();
            for size in [16384, 2 * WINDOW] {
                state
                    .node
                    .put("to/peer", json!("x".repeat(size)), Value::Null, 10);
            }
            format!("{}/to/peer", state.node.id.0)
        };
        timeout(Duration::from_secs(5), async {
            let (mut link, task) = peers.connect(&hive, "peer").await?;
            link.write(&json!(["open", 7, feed])).await?;
            let first = loop {
                let frame = link.read().await?;
                if frame[0] == "data" {
                    break frame;
                }
                assert_eq!(frame[0], "open");
            };
            assert_eq!(first[1], 7);
            assert_eq!(first[2][0][0], 1);
            // Neither direction fits in Wire credit. Don't drain the second frame
            // until the peer has been able to send a complete second request.
            link.write(&json!(["open", 8, "private", {}, "y".repeat(2 * WINDOW)]))
                .await?;
            let second = link.read().await?;
            assert_eq!(second[1], 7);
            assert_eq!(second[2][0][0], 2);
            assert_eq!(second[2][0][1].as_str().unwrap().len(), 2 * WINDOW);
            assert_eq!(link.read().await?, json!(["data", 8, null]));
            drop(link);
            assert!(task.await?.is_err());
            Result::Ok(())
        })
        .await?
    }

    struct Peers {
        _host: GatewayManager,
        _peer: GatewayManager,
        client: dsh_protocol::gateway::Connection,
        incoming: dsh_protocol::gateway::Connection,
    }
    impl Peers {
        async fn new(root: &tempfile::TempDir) -> Result<Self> {
            let gateway = |name: &str| {
                GatewayManager::load(
                    &root.path().join(name),
                    name.into(),
                    "1".into(),
                    "fixture".into(),
                )
            };
            let host = gateway("host")?;
            let peer = gateway("peer")?;
            let mut server = host.listen("127.0.0.1:0".parse()?, None).await?;
            let (uri, _) = host.pair(server.bound)?;
            let (client, _) = peer.join(&uri).await?;
            let incoming = server.accept().await?;
            Ok(Self {
                _host: host,
                _peer: peer,
                client,
                incoming,
            })
        }
        async fn connect(
            &self,
            hive: &Hive,
            name: &str,
        ) -> Result<(HiveLink, tokio::task::JoinHandle<Result<()>>)> {
            let stream = self.client.wire.open("hive")?;
            let remote = self.incoming.wire.accept().await?;
            let h = hive.clone();
            let task = tokio::spawn(async move { h.serve(remote).await });
            let mut link = HiveLink::connect(stream, &HiveNodeId(name.into())).await?;
            // The first routing frame is sent after the writer has been installed.
            link.read().await?;
            Ok((link, task))
        }
    }
    async fn control_roundtrip(link: &mut HiveLink) -> Result<()> {
        link.write(&json!(["open", 8, "forbidden"])).await?;
        loop {
            let frame = link.read().await?;
            if frame[0] == "data" {
                assert_eq!(frame, json!(["data", 8, null]));
                return Ok(());
            }
        }
    }
    #[tokio::test]
    async fn silent_hive_reader_exits_on_replacement() -> Result<()> {
        let root = tempfile::tempdir()?;
        let peers = Peers::new(&root).await?;
        let hive = Hive::start(Hub::simulation(root.path())?);
        timeout(Duration::from_secs(5), async {
            let (_silent, old) = peers.connect(&hive, "peer").await?;
            let (mut b, new) = peers.connect(&hive, "peer").await?;
            timeout(Duration::from_millis(500), old).await???;
            control_roundtrip(&mut b).await?;
            drop(b);
            assert!(new.await?.is_err());
            assert!(!hive.0.lock().unwrap().writers.contains_key("peer"));
            Result::Ok(())
        })
        .await?
    }
    #[test]
    fn peer_queue_limits_jsonl_bytes_not_batches() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (cancel, _cancelled) = oneshot::channel();
        let writer = PeerWriter {
            tx,
            queued: Arc::default(),
            _cancel: cancel,
        };
        assert!(writer.enqueue(vec![0; 3], 10));
        assert!(writer.enqueue(vec![0; 7], 10));
        assert!(!writer.enqueue(vec![0; 1], 10));
        assert_eq!(writer.queued.load(Relaxed), 10);
    }
    #[tokio::test]
    async fn slow_hive_control_consumer_is_disconnected_without_blocking_peers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let peers = Peers::new(&root).await?;
        let hive = Hive::start(Hub::simulation(root.path())?);
        hive.0.lock().unwrap().queue_limit = 32 * 1024;
        timeout(Duration::from_secs(5), async {
            let (slow, stalled) = peers.connect(&hive, "slow").await?;
            let (mut fast, active) = peers.connect(&hive, "fast").await?;
            assert_eq!(hive.0.lock().unwrap().node.flight("slow").unwrap().0, 0);
            let (_unread, mut writer) = slow.into_split();
            // Rejected opens generate control responses but never consume feed credit.
            let requests = b"[\"open\",8,\"forbidden\"]\n".repeat(20_000);
            let flood = tokio::spawn(async move { writer.write_batch(&requests).await });
            control_roundtrip(&mut fast).await?;
            stalled.await??;
            control_roundtrip(&mut fast).await?;
            {
                let s = hive.0.lock().unwrap();
                assert!(!s.writers.contains_key("slow"));
                assert!(s.node.flight("slow").is_none());
                assert_eq!(s.writers["fast"].queued.load(Relaxed), 0);
            }
            let _ = flood.await?;
            drop(fast);
            assert!(active.await?.is_err());
            Result::Ok(())
        })
        .await?
    }
}
