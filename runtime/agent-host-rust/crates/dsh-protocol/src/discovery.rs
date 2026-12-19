use dsh_types::GatewayDeviceId;
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::watch,
    time::{Instant, timeout_at},
};
pub const DISCOVERY_PORT: u16 = 47115;
pub const MAX_QUERY_BYTES: usize = 256;
#[derive(Serialize, Deserialize)]
pub struct Query {
    #[serde(default)]
    pub dshgo: u8,
    pub find: GatewayDeviceId,
}
#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub dshgo: u8,
    pub here: GatewayDeviceId,
    pub port: u16,
}

pub fn addresses(bound: SocketAddr) -> io::Result<Vec<String>> {
    if !bound.ip().is_unspecified() {
        return Ok(vec![bound.to_string()]);
    }
    let mut addrs: Vec<_> = if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|i| !i.is_loopback() && i.ip().is_ipv4())
        .map(|i| SocketAddr::new(i.ip(), bound.port()).to_string())
        .collect();
    if addrs.is_empty() {
        addrs.push(format!("127.0.0.1:{}", bound.port()))
    }
    Ok(addrs)
}
pub fn broadcasts() -> io::Result<Vec<SocketAddr>> {
    let mut targets = vec![(Ipv4Addr::BROADCAST, DISCOVERY_PORT).into()];
    for i in if_addrs::get_if_addrs()? {
        if let if_addrs::IfAddr::V4(v) = i.addr
            && !v.ip.is_loopback()
        {
            let addr = (
                Ipv4Addr::from(u32::from(v.ip) | !u32::from(v.netmask)),
                DISCOVERY_PORT,
            )
                .into();
            if !targets.contains(&addr) {
                targets.push(addr);
            }
        }
    }
    Ok(targets)
}
pub async fn locate(find: GatewayDeviceId, targets: &[SocketAddr]) -> io::Result<Vec<String>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    let query = serde_json::to_vec(&Query { dshgo: 1, find })?;
    let mut sent = false;
    let mut error = None;
    for addr in targets {
        match socket.send_to(&query, addr).await {
            Ok(_) => sent = true,
            Err(e) => error = Some(e),
        }
    }
    if !sent {
        return Err(error.unwrap_or_else(|| crate::invalid("no discovery targets")));
    }
    let mut buf = vec![0; 65536];
    let mut found = Vec::new();
    let until = Instant::now() + Duration::from_millis(800);
    while let Ok(res) = timeout_at(until, socket.recv_from(&mut buf)).await {
        let (n, from) = res?;
        if n <= MAX_QUERY_BYTES
            && let Ok(r) = serde_json::from_slice::<Reply>(&buf[..n])
            && r.dshgo == 1
            && r.here == find
            && r.port != 0
        {
            let addr = SocketAddr::new(from.ip(), r.port).to_string();
            if !found.contains(&addr) {
                found.push(addr)
            }
        }
    }
    Ok(found)
}
async fn respond(
    bind: SocketAddr,
    here: GatewayDeviceId,
    port: u16,
    status: &watch::Sender<io::Result<SocketAddr>>,
) -> io::Result<()> {
    let udp = UdpSocket::bind(bind).await?;
    let _ = status.send_replace(Ok(udp.local_addr()?));
    let reply = serde_json::to_vec(&Reply {
        dshgo: 1,
        here,
        port,
    })?;
    let mut buf = vec![0; 65536];
    loop {
        let (n, from) = udp.recv_from(&mut buf).await?;
        if n <= MAX_QUERY_BYTES
            && let Ok(q) = serde_json::from_slice::<Query>(&buf[..n])
            && q.find == here
        {
            udp.send_to(&reply, from).await?;
        }
    }
}
/// Dropping the status receiver stops the responder, including during rebind.
pub fn serve(
    bind: SocketAddr,
    here: GatewayDeviceId,
    port: u16,
) -> watch::Receiver<io::Result<SocketAddr>> {
    let (tx, rx) = watch::channel(Err(io::ErrorKind::WouldBlock.into()));
    tokio::spawn(async move {
        let run = async {
            loop {
                if let Err(e) = respond(bind, here, port, &tx).await {
                    let _ = tx.send_replace(Err(e));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };
        tokio::select! {
            _ = tx.closed() => (),
            _ = run => (),
        }
    });
    rx
}
