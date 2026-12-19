use crate::{Result, hive::Hive};
use dsh_agents::{ChannelError, HostHttpService, PeerContext, server::Gateway};
use dsh_protocol::{
    discovery,
    gateway::{Connection, GatewayManager, Server},
    wire::WireStream,
};
use dsh_types::GatewayDeviceId;
use serde_json::{Value, json};
use std::{collections::HashSet, io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub struct Network {
    gateway: GatewayManager,
    bound: SocketAddr,
    states: watch::Sender<Value>,
    joined: mpsc::UnboundedSender<Connection>,
}
impl Network {
    pub fn new(
        gateway: GatewayManager,
        bound: SocketAddr,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<Connection>)> {
        let (joined, rx) = mpsc::unbounded_channel();
        let network = Arc::new(Self {
            gateway,
            bound,
            states: watch::channel(
                json!({"firewall":null,"addresses":discovery::addresses(bound)?}),
            )
            .0,
            joined,
        });
        network.update(None);
        Ok((network, rx))
    }
    fn check_firewall(&self) {
        #[cfg(windows)]
        let net = self.clone();
        #[cfg(windows)]
        tokio::task::spawn_blocking(move || {
            let check = || dsh_os::FirewallCom::new()?.inbound_state(&std::env::current_exe()?);
            net.firewall_result(check());
        });
    }
    #[cfg(any(windows, test))]
    fn firewall_result(&self, result: io::Result<&str>) {
        if let Err(e) = &result {
            eprintln!("firewall: {e}");
        }
        self.states
            .send_modify(|s| s["firewall"] = json!(result.ok()));
    }
    fn publish(&self) -> Value {
        let addresses = discovery::addresses(self.bound)
            .map_err(|e| eprintln!("interfaces: {e}"))
            .ok();
        self.update(addresses)
    }
    fn update(&self, addresses: Option<Vec<String>>) -> Value {
        self.states.send_if_modified(|v|{
            let addresses = addresses.unwrap_or_else(|| v["addresses"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect());
            let devices:Vec<_>=self.gateway.devices().into_iter().map(|d|{
                let online=self.gateway.online(d.id).is_some();
                json!({"id":d.id,"name":d.name,"kind":d.kind,"platform":d.platform,"online":online,"lastSeen":d.last_seen,"path":online.then_some("lan")})
            }).collect();
            let pairing=self.gateway.pairing(&addresses).map(|(link,expires)|json!({"link":link,"expires":expires}));
            let next=json!({"v":1,"id":self.gateway.identity().id(),"name":self.gateway.name(),"port":self.bound.port(),"addresses":addresses,"listening":true,"devices":devices,"pairing":pairing,"firewall":v["firewall"]});
            if next == *v {return false;}
            *v=next;
            true
        });
        self.states.borrow().clone()
    }
    fn maintain(&self, id: GatewayDeviceId) {
        let mut rx = self.gateway.maintain(id);
        let network = self.clone();
        tokio::spawn(async move {
            while let Some(result) = rx.recv().await {
                match result {
                    Ok(c) => {
                        if network.joined.send(c).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        eprintln!("redial: {e}");
                        network.publish();
                    }
                }
            }
        });
    }
    pub async fn run(
        self: Arc<Self>,
        mut server: Server,
        mut rx: mpsc::UnboundedReceiver<Connection>,
        host: HostHttpService,
    ) {
        self.check_firewall();
        let hive = Hive::start(host.hub.clone());
        let mut active = HashSet::new();
        let (tx, mut finished) = mpsc::unbounded_channel();
        for dev in self.gateway.devices() {
            if dev.dial {
                self.maintain(dev.id)
            }
        }
        let mut refresh = tokio::time::interval(Duration::from_secs(2));
        loop {
            let conn = tokio::select! {
                _ = refresh.tick() => { self.publish(); continue },
                incoming=server.accept()=>match incoming {Ok(c)=>c,Err(e)=>{eprintln!("gateway: {e}");continue}},
                Some(c)=rx.recv()=>c,
                Some(generation)=finished.recv()=>{active.remove(&generation);self.publish();continue},
            };
            if !active.insert(conn.generation) {
                continue;
            }
            self.publish();
            let done = tx.clone();
            let host = host.clone();
            let hive = hive.clone();
            tokio::spawn(async move {
                if conn.dialed {
                    match conn.wire.open("hive") {
                        Ok(s) => serve(s, conn.id, &host, &hive),
                        Err(e) => eprintln!("open hive: {e}"),
                    }
                }
                while let Ok(s) = conn.wire.accept().await {
                    serve(s, conn.id, &host, &hive)
                }
                let _ = done.send(conn.generation);
            });
        }
    }
}
fn serve(stream: WireStream, device: GatewayDeviceId, host: &HostHttpService, hive: &Hive) {
    let host = host.clone();
    let hive = hive.clone();
    tokio::spawn(async move {
        match stream.service.as_str() {
            "agents" => {
                if let Err(e) = host
                    .serve_virtual_stream(stream, PeerContext { device })
                    .await
                {
                    eprintln!("agents stream: {e}")
                }
            }
            "dsh" => {
                let mut stream = stream;
                let result: Result<()> = async {
                    let _tunnel = host.dsh_tunnel()?;
                    let port = tokio::select! {
                        biased;
                        _ = stream.cancelled() => return Ok(()),
                        port = host.dsh_port() => port?,
                    };
                    let mut web = tokio::select! {
                        biased;
                        _ = stream.cancelled() => return Ok(()),
                        web = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)) => web?,
                    };
                    tokio::io::copy_bidirectional(&mut stream, &mut web).await?;
                    Ok(())
                }
                .await;
                if let Err(e) = result {
                    stream.reset(&e.to_string());
                }
            }
            "hive" => {
                if let Err(e) = hive.serve(stream).await {
                    eprintln!("hive stream: {e}")
                }
            }
            _ => stream.reset("unknown service"),
        }
    });
}
fn bad(message: &str) -> ChannelError {
    ChannelError {
        code: "bad-request".into(),
        message: message.into(),
    }
}
#[async_trait::async_trait]
impl Gateway for Network {
    fn states(&self) -> watch::Receiver<Value> {
        self.states.subscribe()
    }
    async fn command(&self, m: Value) -> std::result::Result<Value, ChannelError> {
        match m["action"].as_str() {
            Some("pair") => {
                let (_, expires) = self.gateway.pair(self.bound)?;
                let net = self.clone();
                tokio::spawn(async move {
                    let deadline = std::time::UNIX_EPOCH + Duration::from_millis(expires);
                    tokio::time::sleep(
                        deadline
                            .duration_since(std::time::SystemTime::now())
                            .unwrap_or_default(),
                    )
                    .await;
                    net.publish();
                });
            }
            Some("cancel") => self.gateway.cancel(),
            Some("remove") => self.gateway.remove(
                m["id"]
                    .as_str()
                    .ok_or_else(|| bad("missing device id"))?
                    .parse()
                    .map_err(bad)?,
            )?,
            Some("rename") => {
                let name = m["name"].as_str().unwrap_or("").trim();
                if name.is_empty() || name.encode_utf16().count() > 64 {
                    return Err(bad("invalid name"));
                }
                self.gateway.rename(name.into(), self.bound.port())?;
            }
            Some("join") => {
                let (c, _) = self
                    .gateway
                    .join(m["link"].as_str().ok_or_else(|| bad("expected link"))?)
                    .await?;
                self.maintain(c.id);
                self.joined
                    .send(c)
                    .map_err(|_| io::Error::other("gateway stopped"))?;
            }
            Some("firewall") => self.check_firewall(),
            _ => return Err(bad("unknown gateway action")),
        }
        Ok(self.publish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn dsh_tunnel_keeps_host_busy_until_copy_is_cancelled() -> Result<()> {
        let root = tempfile::tempdir()?;
        let host =
            HostHttpService::new(dsh_agents::Hub::simulation(root.path())?, "fixture".into())?;
        let guard = host.dsh_tunnel()?;
        let (mut incoming, _peer) = tokio::io::duplex(16);
        let (mut web, _server) = tokio::io::duplex(16);
        let task = tokio::spawn(async move {
            let _tunnel = guard;
            tokio::io::copy_bidirectional(&mut incoming, &mut web).await
        });
        tokio::task::yield_now().await;
        assert!(host.hub.busy());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!host.hub.busy());
        Ok(())
    }

    #[tokio::test]
    async fn pairing_follows_interfaces_and_recheck_clears_missing() -> Result<()> {
        let root = tempfile::tempdir()?;
        let g = GatewayManager::load(root.path(), "test".into(), "1".into(), "test".into())?;
        let (net, _rx) = Network::new(g, "127.0.0.1:1234".parse()?)?;
        let initial = net.command(json!({"action":"pair"})).await?;
        let mut states = net.states();
        net.update(Some(vec!["192.0.2.5:1234".into()]));
        states.changed().await?;
        let state = states.borrow_and_update().clone();
        assert_eq!(state["pairing"]["expires"], initial["pairing"]["expires"]);
        assert!(
            state["pairing"]["link"]
                .as_str()
                .is_some_and(|s| s.ends_with("&a=192.0.2.5:1234"))
        );
        net.states.send_modify(|v| v["firewall"] = "missing".into());
        net.firewall_result(Err(io::ErrorKind::PermissionDenied.into()));
        assert!(states.borrow()["firewall"].is_null());
        net.gateway.cancel();
        net.update(None);
        assert!(states.borrow()["pairing"].is_null());
        Ok(())
    }
}
