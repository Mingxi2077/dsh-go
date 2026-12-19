use crate::Result;
use dsh_agents::Hub;
use dsh_protocol::{
    hive::{Event, HiveLink, HiveNode, allowed_feed},
    wire::WireStream,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

// All wires share one routing table and one boot identity. Never hold it during socket I/O.
#[derive(Clone)]
pub struct Hive(Arc<Mutex<State>>);
struct State {
    hub: Hub,
    node: HiveNode,
    writers: HashMap<String, mpsc::UnboundedSender<Value>>,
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
        let mut link = HiveLink::connect(stream, &id).await?;
        let peer = link.peer.clone();
        let (tx, mut rx) = mpsc::unbounded_channel();
        {
            let mut s = self.0.lock().expect("hive lock poisoned");
            s.writers.insert(peer.clone(), tx.clone());
            s.node.link(&peer);
            s.subscribe(format!("{peer}/hive"));
            s.subscribe(format!("{peer}/talk"));
            s.refresh();
            s.pump()?;
        }
        let result = async {
            loop {
                tokio::select! {
                    frame=link.read()=>{
                        let frame=frame?;
                        let mut s=self.0.lock().expect("hive lock poisoned");
                        if !s.writers.get(&peer).is_some_and(|w| w.same_channel(&tx)) { break; }
                        s.node.receive(&peer,frame)?;
                        s.pump()?;
                    },
                    Some(frame)=rx.recv()=>link.write(&frame).await?,
                }
            }
            Ok(())
        }
        .await;
        let mut s = self.0.lock().expect("hive lock poisoned");
        if s.writers.get(&peer).is_some_and(|v| v.same_channel(&tx)) {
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
            let events = self.node.drain();
            if events.is_empty() {
                return Ok(());
            }
            for event in events {
                match event {
                    Event::Frame(peer, frame) => {
                        if let Some(writer) = self.writers.get(&peer) {
                            let _ = writer.send(frame);
                        }
                    }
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
    async fn stale_hive_reader_exits_after_replacement_disconnects() -> Result<()> {
        let root = tempfile::tempdir()?;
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
        let hive = Hive::start(Hub::simulation(root.path())?);
        let connect = async || -> Result<_> {
            let stream = client.wire.open("hive")?;
            let remote = incoming.wire.accept().await?;
            let h = hive.clone();
            let task = tokio::spawn(async move { h.serve(remote).await });
            let mut link = HiveLink::connect(stream, &HiveNodeId("peer".into())).await?;
            // The first routing frame is sent after the writer has been installed.
            link.read().await?;
            Ok((link, task))
        };
        timeout(Duration::from_secs(5), async {
            let (mut a, old) = connect().await?;
            let (b, new) = connect().await?;
            drop(b);
            assert!(new.await?.is_err());
            assert!(!hive.0.lock().unwrap().writers.contains_key("peer"));
            a.write(&json!(["late"])).await?;
            old.await??;
            Result::Ok(())
        })
        .await?
    }
}
