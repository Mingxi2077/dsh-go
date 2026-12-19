use crate::{
    discovery,
    identity::{self, Identity, key},
    invalid,
    noise::{self, Handshake, Noise, Session, Transport},
    now_ms,
    pair::{Link, Ticket},
    wire::{Frame, Kind, Wire},
};
use dsh_types::{GatewayDeviceId as Id, js_platform_name, simultaneous_dial_initiator_wins};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    task::JoinSet,
    time::{sleep, timeout},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: Id,
    #[serde(with = "key")]
    pub public_key: [u8; 32],
    pub name: String,
    #[serde(default)]
    pub platform: String,
    pub kind: String,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dial: bool,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}
#[derive(Clone)]
pub struct Connection {
    pub id: Id,
    pub wire: Wire,
    pub dialed: bool,
    pub generation: u64,
}
struct State {
    name: String,
    ticket: Option<Ticket>,
    devices: HashMap<Id, Device>,
    online: HashMap<Id, Connection>,
    revoked: HashMap<Id, u64>,
    generation: u64,
}
struct Inner {
    identity: Identity,
    version: String,
    token: String,
    dir: PathBuf,
    state: Mutex<State>,
}
impl Drop for Inner {
    fn drop(&mut self) {
        for c in self
            .state
            .get_mut()
            .expect("state lock poisoned")
            .online
            .values()
        {
            c.wire.close()
        }
    }
}
#[derive(Clone)]
pub struct GatewayManager(Arc<Inner>);
pub struct Server {
    pub bound: SocketAddr,
    pub discovery: Option<watch::Receiver<io::Result<SocketAddr>>>,
    incoming: mpsc::Receiver<io::Result<Connection>>,
    _tasks: JoinSet<()>,
}
impl Server {
    pub async fn accept(&mut self) -> io::Result<Connection> {
        self.incoming
            .recv()
            .await
            .ok_or(io::ErrorKind::NotConnected)?
    }
}
fn refused(code: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, code.to_owned())
}
fn text(v: &Value, max: usize) -> String {
    let units: Vec<_> = v
        .as_str()
        .unwrap_or_default()
        .encode_utf16()
        .take(max)
        .collect();
    String::from_utf16_lossy(&units)
}
#[derive(Serialize)]
struct Hello<'a> {
    v: u8,
    name: &'a str,
    platform: &'static str,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pair: Option<&'a str>,
}
#[derive(Serialize)]
struct Reply<'a> {
    v: u8,
    name: &'a str,
    id: Id,
    platform: &'static str,
    version: &'a str,
    token: &'a str,
}
struct Dialed {
    socket: TcpStream,
    session: Session,
    reply: Value,
}
impl GatewayManager {
    /// `dir` is the agents/gateway directory, not the agents data root.
    pub fn load(dir: &Path, name: String, version: String, token: String) -> io::Result<Self> {
        let identity = Identity::load_or_create(dir, name)?;
        let list: Vec<Device> = match fs::read(dir.join("devices.json")) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e),
        };
        let devices = list.into_iter().map(|d| (d.id, d)).collect();
        let state = Mutex::new(State {
            name: identity.name.clone(),
            ticket: None,
            devices,
            online: HashMap::new(),
            revoked: HashMap::new(),
            generation: 0,
        });
        Ok(Self(Arc::new(Inner {
            identity,
            version,
            token,
            dir: dir.into(),
            state,
        })))
    }
    pub fn identity(&self) -> &Identity {
        &self.0.identity
    }
    pub fn devices(&self) -> Vec<Device> {
        self.0
            .state
            .lock()
            .expect("state lock poisoned")
            .devices
            .values()
            .cloned()
            .collect()
    }
    pub fn online(&self, id: Id) -> Option<Connection> {
        self.0
            .state
            .lock()
            .expect("state lock poisoned")
            .online
            .get(&id)
            .filter(|c| !c.wire.is_closed())
            .cloned()
    }
    fn save(&self, s: &State) -> io::Result<()> {
        identity::save(
            &self.0.dir.join("devices.json"),
            &s.devices.values().collect::<Vec<_>>(),
        )
    }
    pub fn remove(&self, id: Id) -> io::Result<()> {
        let mut s = self.0.state.lock().expect("state lock poisoned");
        self.remove_locked(&mut s, id)
    }
    fn remove_locked(&self, s: &mut State, id: Id) -> io::Result<()> {
        let device = s.devices.remove(&id).ok_or(io::ErrorKind::NotFound)?;
        if let Err(e) = self.save(s) {
            s.devices.insert(id, device);
            return Err(e);
        }
        *s.revoked.entry(id).or_default() += 1;
        if let Some(c) = s.online.remove(&id) {
            c.wire.close()
        }
        Ok(())
    }
    pub fn name(&self) -> String {
        self.0
            .state
            .lock()
            .expect("state lock poisoned")
            .name
            .clone()
    }
    pub fn rename(&self, name: String, port: u16) -> io::Result<()> {
        let mut state = self.0.state.lock().expect("state lock poisoned");
        let mut identity = self.identity().clone();
        identity.name = name.clone();
        identity.port = port;
        identity.save(&self.0.dir)?;
        state.name = name;
        Ok(())
    }
    pub fn pairing(&self, addresses: &[String]) -> Option<(String, u64)> {
        let mut s = self.0.state.lock().expect("state lock poisoned");
        s.ticket.take_if(|t| t.expires <= now_ms());
        let ticket = s.ticket.as_ref()?;
        let mut id = self.identity().clone();
        id.name = s.name.clone();
        Some((ticket.uri(&id, addresses), ticket.expires))
    }
    pub fn pair(&self, bound: SocketAddr) -> io::Result<(String, u64)> {
        let addresses = discovery::addresses(bound)?;
        let mut s = self.0.state.lock().expect("state lock poisoned");
        let mut id = self.identity().clone();
        id.name = s.name.clone();
        let t = Ticket::issue(&mut s.ticket, now_ms())?;
        Ok((t.uri(&id, &addresses), t.expires))
    }
    pub fn cancel(&self) {
        self.0.state.lock().expect("state lock poisoned").ticket = None;
    }
    pub async fn listen(&self, addr: SocketAddr, udp: Option<u16>) -> io::Result<Server> {
        let listener = if addr.port() == 0 && self.identity().port != 0 {
            match TcpListener::bind(SocketAddr::new(addr.ip(), self.identity().port)).await {
                Ok(l) => l,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    TcpListener::bind(addr).await?
                }
                Err(e) => return Err(e),
            }
        } else {
            TcpListener::bind(addr).await?
        };
        let bound = listener.local_addr()?;
        let mut saved = serde_json::to_value(self.identity())?;
        saved["port"] = bound.port().into();
        identity::save(&self.0.dir.join("identity.json"), &saved)?;
        let discovery = udp.map(|port| {
            discovery::serve(
                SocketAddr::new(bound.ip(), port),
                self.identity().id(),
                bound.port(),
            )
        });
        let (tx, incoming) = mpsc::channel(32);
        let mut tasks = JoinSet::new();
        let host = self.clone();
        tasks.spawn(async move {
            let mut jobs = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = match result {
                            Ok(pair) => pair,
                            Err(e) => { let _ = tx.send(Err(e)).await; break; }
                        };
                        if jobs.len() >= 16 { continue; }
                        let host = host.clone();
                        jobs.spawn(async move {
                            timeout(Duration::from_secs(10), host.accept(socket)).await?
                        });
                    }
                    Some(result) = jobs.join_next() => {
                        let incoming = result.map_err(io::Error::other).and_then(|r| r);
                        if let Err(e) = tx.try_send(incoming)
                            && let Ok(c) = e.into_inner()
                            && !c.dialed
                        {
                            c.wire.close();
                        }
                    }
                }
            }
        });
        Ok(Server {
            bound,
            discovery,
            incoming,
            _tasks: tasks,
        })
    }
    fn admit(&self, public_key: [u8; 32], hello: &Value) -> io::Result<(Device, u64)> {
        if hello["v"] != 1 {
            return Err(refused("version"));
        }
        let mut s = self.0.state.lock().expect("state lock poisoned");
        let id = Id::from_public_key(&public_key);
        if s.devices
            .get(&id)
            .is_some_and(|d| d.public_key != public_key)
        {
            return Err(refused("unknown"));
        }
        let paired = hello["pair"]
            .as_str()
            .is_some_and(|secret| Ticket::consume(&mut s.ticket, secret, now_ms()));
        let generation = *s.revoked.get(&id).unwrap_or(&0);
        if let Some(device) = s.devices.get(&id) {
            return Ok((device.clone(), generation));
        }
        if !paired {
            return Err(refused(if hello.get("pair").is_none() {
                "unknown"
            } else {
                "expired"
            }));
        }
        let mut name = text(&hello["name"], 64);
        if name.is_empty() {
            name = "device".into();
        }
        let device = Device {
            id,
            public_key,
            name,
            platform: text(&hello["platform"], 32),
            kind: if hello["kind"] == "computer" {
                "computer"
            } else {
                "app"
            }
            .into(),
            last_seen: now_ms(),
            addresses: vec![],
            dial: false,
            extra: Default::default(),
        };
        s.devices.insert(id, device.clone());
        if let Err(e) = self.save(&s) {
            s.devices.remove(&id);
            return Err(e);
        }
        Ok((device, generation))
    }
    async fn accept(&self, mut socket: TcpStream) -> io::Result<Connection> {
        socket.set_nodelay(true)?;
        let mut hs = Noise::new(self.identity(), None)?;
        let hello: Value = serde_json::from_slice(
            &hs.read_message(&noise::read_frame(&mut socket, noise::MAX_HELLO).await?)?,
        )?;
        let (device, gen_id) = match self.admit(hs.remote()?, &hello) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let payload = format!(r#"{{"v":1,"error":"{e}"}}"#);
                noise::write_frame(&mut socket, &hs.write_message(payload.as_bytes())?).await?;
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let reply = Reply {
            v: 1,
            name: &self.name(),
            id: self.identity().id(),
            platform: js_platform_name(),
            version: &self.0.version,
            token: &self.0.token,
        };
        noise::write_frame(
            &mut socket,
            &hs.write_message(&serde_json::to_vec(&reply)?)?,
        )
        .await?;
        let mut session = hs.finish()?;
        // IK message one can be replayed. Only a fresh transport record proves liveness.
        let first = Frame::decode(
            &session.open(&noise::read_frame(&mut socket, noise::MAX_HELLO).await?)?,
        )?;
        self.adopt(
            device,
            gen_id,
            Wire::start(socket, session, false, Some(first))?,
            false,
        )
    }
    fn adopt(
        &self,
        mut device: Device,
        gen_id: u64,
        wire: Wire,
        dialed: bool,
    ) -> io::Result<Connection> {
        let id = device.id;
        let mut s = self.0.state.lock().expect("state lock poisoned");
        if *s.revoked.get(&id).unwrap_or(&0) != gen_id
            || s.devices
                .get(&id)
                .is_some_and(|d| d.public_key != device.public_key)
        {
            wire.close();
            return Err(refused("gone"));
        }
        // Save outbound addresses even if the simultaneous inbound wire wins.
        let keep_old = s.online.get(&id).is_some_and(|held| {
            !held.wire.is_closed()
                && held.dialed != dialed
                && dialed
                    != simultaneous_dial_initiator_wins(
                        &self.identity().public_key,
                        &device.public_key,
                    )
        });
        if !dialed {
            device = s.devices[&id].clone();
        }
        device.last_seen = now_ms();
        let old = s.devices.insert(id, device);
        if let Err(e) = self.save(&s) {
            s.devices.remove(&id);
            if let Some(d) = old {
                s.devices.insert(id, d);
            }
            wire.close();
            return Err(e);
        }
        if keep_old {
            wire.close();
            return Ok(s.online[&id].clone());
        }
        s.generation += 1;
        let generation = s.generation;
        let c = Connection {
            id,
            wire: wire.clone(),
            dialed,
            generation,
        };
        if let Some(old) = s.online.insert(id, c.clone()) {
            old.wire.close();
        }
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            wire.closed().await;
            if let Some(host) = weak.upgrade() {
                let mut s = host.state.lock().expect("state lock poisoned");
                if s.online
                    .get(&id)
                    .is_some_and(|c| c.generation == generation)
                {
                    s.online.remove(&id);
                }
            }
        });
        Ok(c)
    }
    async fn dial(
        &self,
        addresses: &[String],
        key: &[u8; 32],
        pair: Option<&str>,
        limit: Duration,
    ) -> io::Result<Dialed> {
        let hello = serde_json::to_vec(&Hello {
            v: 1,
            name: &self.name(),
            platform: js_platform_name(),
            kind: "computer",
            pair,
        })?;
        let mut last = io::Error::from(io::ErrorKind::AddrNotAvailable);
        for addr in addresses {
            let attempt = async {
                let mut socket =
                    timeout(Duration::from_secs(3), TcpStream::connect(addr)).await??;
                socket.set_nodelay(true)?;
                timeout(limit, async {
                    let mut hs = Noise::new(self.identity(), Some(key))?;
                    noise::write_frame(&mut socket, &hs.write_message(&hello)?).await?;
                    let reply: Value = serde_json::from_slice(&hs.read_message(
                        &noise::read_frame(&mut socket, noise::MAX_HANDSHAKE).await?,
                    )?)?;
                    if let Some(e) = reply["error"].as_str() {
                        return Err(refused(e));
                    }
                    if reply["v"] != 1 || reply["id"] != json!(Id::from_public_key(key)) {
                        return Err(invalid("bad gateway reply"));
                    }
                    let mut session = hs.finish()?;
                    let ping = session.seal(&Frame::new(Kind::Ping, 0, vec![]).encode())?;
                    noise::write_frame(&mut socket, &ping).await?;
                    Ok(Dialed {
                        socket,
                        session,
                        reply,
                    })
                })
                .await?
            }
            .await;
            match attempt {
                Ok(d) => return Ok(d),
                Err(e)
                    if e.kind() == io::ErrorKind::PermissionDenied
                        && matches!(e.to_string().as_str(), "unknown" | "version" | "expired") =>
                {
                    return Err(e);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
    pub async fn join(&self, uri: &str) -> io::Result<(Connection, Value)> {
        self.join_with_timeout(uri, Duration::from_secs(10)).await
    }
    pub async fn join_with_timeout(
        &self,
        uri: &str,
        limit: Duration,
    ) -> io::Result<(Connection, Value)> {
        let link = Link::parse(uri)?;
        let id = Id::from_public_key(&link.public_key);
        let gen_id = *self
            .0
            .state
            .lock()
            .expect("state lock poisoned")
            .revoked
            .get(&id)
            .unwrap_or(&0);
        let d = self
            .dial(&link.addresses, &link.public_key, Some(&link.secret), limit)
            .await?;
        let mut name = text(&d.reply["name"], 64);
        if name.is_empty() {
            name = link.name;
        }
        let device = Device {
            id,
            public_key: link.public_key,
            name,
            platform: text(&d.reply["platform"], 32),
            kind: "computer".into(),
            last_seen: now_ms(),
            addresses: link.addresses,
            dial: true,
            extra: Default::default(),
        };
        let c = self.adopt(
            device,
            gen_id,
            Wire::start(d.socket, d.session, true, None)?,
            true,
        )?;
        Ok((c, d.reply))
    }
    pub async fn reconnect(
        &self,
        id: Id,
        targets: Option<&[SocketAddr]>,
    ) -> io::Result<Connection> {
        let (mut device, gen_id) = {
            let s = self.0.state.lock().expect("state lock poisoned");
            (
                s.devices.get(&id).cloned().ok_or(io::ErrorKind::NotFound)?,
                *s.revoked.get(&id).unwrap_or(&0),
            )
        };
        let key = device.public_key;
        if Id::from_public_key(&key) != id {
            return Err(invalid("device key mismatch"));
        }
        let limit = Duration::from_secs(10);
        let d = match self.dial(&device.addresses, &key, None, limit).await {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(e) => {
                let mut found = match targets {
                    Some(t) => discovery::locate(id, t).await?,
                    None => discovery::locate(id, &discovery::broadcasts()?).await?,
                };
                found.retain(|a| !device.addresses.contains(a));
                if found.is_empty() {
                    return Err(e);
                }
                let d = self.dial(&found, &key, None, limit).await?;
                found.extend(device.addresses);
                found.truncate(4);
                device.addresses = found;
                d
            }
        };
        self.adopt(
            device,
            gen_id,
            Wire::start(d.socket, d.session, true, None)?,
            true,
        )
    }
    /// Run one device's redial loop. Dropping the receiver cancels any pending discovery/dial.
    pub fn maintain(&self, id: Id) -> mpsc::Receiver<io::Result<Connection>> {
        let (tx, rx) = mpsc::channel(4);
        let host = self.clone();
        let generation = *self
            .0
            .state
            .lock()
            .expect("state lock poisoned")
            .revoked
            .get(&id)
            .unwrap_or(&0);
        tokio::spawn(async move {
            tokio::select! {
                _ = tx.closed() => (),
                _ = host.redial(id, generation, &tx) => (),
            }
        });
        rx
    }
    async fn redial(&self, id: Id, generation: u64, tx: &mpsc::Sender<io::Result<Connection>>) {
        let mut wait = 1;
        loop {
            if let Some(c) = self.online(id) {
                c.wire.closed().await;
            }
            if *self
                .0
                .state
                .lock()
                .expect("state lock poisoned")
                .revoked
                .get(&id)
                .unwrap_or(&0)
                != generation
            {
                return;
            }
            match self.reconnect(id, None).await {
                Ok(c) => {
                    wait = 1;
                    let _ = tx.send(Ok(c.clone())).await;
                    c.wire.closed().await;
                }
                Err(e) => {
                    let removed = e.kind() == io::ErrorKind::NotFound;
                    let unknown =
                        e.kind() == io::ErrorKind::PermissionDenied && e.to_string() == "unknown";
                    let _ = tx.try_send(Err(e));
                    if removed {
                        return;
                    }
                    if unknown {
                        let mut s = self.0.state.lock().expect("state lock poisoned");
                        if *s.revoked.get(&id).unwrap_or(&0) == generation
                            && !s.online.contains_key(&id)
                            && let Err(e) = self.remove_locked(&mut s, id)
                        {
                            let _ = tx.try_send(Err(e));
                        }
                        return;
                    }
                    wait = (wait * 2).min(60);
                }
            }
            sleep(Duration::from_secs(wait)).await;
        }
    }
}
