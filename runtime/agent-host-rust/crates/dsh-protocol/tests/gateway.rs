use dsh_protocol::{
    discovery,
    gateway::GatewayManager,
    noise::{self, Handshake, Noise},
    pair::{Link, Ticket},
    wire::{WINDOW, WireStream},
};
use serde_json::json;
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    time::timeout,
};
fn local() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}
fn host(root: &tempfile::TempDir, name: &str) -> GatewayManager {
    GatewayManager::load(
        &root.path().join(name),
        name.into(),
        "1".into(),
        "synthetic".into(),
    )
    .unwrap()
}
#[tokio::test]
async fn g2_04_bad_then_slow_then_good_and_refusal() {
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let b = host(&root, "b");
    let server = a.listen(local(), None).await.unwrap();
    let bad = TcpListener::bind(local()).await.unwrap();
    let slow = TcpListener::bind(local()).await.unwrap();
    let (uri, _) = a.pair(server.bound).unwrap();
    let candidates = uri.replace(
        "&a=",
        &format!(
            "&a={},{},",
            bad.local_addr().unwrap(),
            slow.local_addr().unwrap()
        ),
    );
    let run = async {
        let (mut wrong, _) = bad.accept().await.unwrap();
        wrong.write_all(b"bad").await.unwrap();
        drop(wrong);
        let (_silent, _) = slow.accept().await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
    };
    let (_, result) = tokio::join!(
        run,
        b.join_with_timeout(&candidates, Duration::from_millis(150))
    );
    let (_c, _) = result.unwrap();
    let stranger = host(&root, "c");
    let failure = stranger
        .join_with_timeout(
            &format!("{uri},{}", bad.local_addr().unwrap()),
            Duration::from_millis(200),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(failure.to_string(), "expired");
    assert!(
        timeout(Duration::from_millis(50), bad.accept())
            .await
            .is_err()
    );
}
#[test]
fn g2_10_ticket_renewal_expiry_and_interface_change() {
    let root = tempfile::tempdir().unwrap();
    let h = host(&root, "a 蜂+!");
    let mut t = None;
    let issue = |t: &mut Option<Ticket>, now, addr: &str| {
        Ticket::issue(t, now)
            .unwrap()
            .uri(h.identity(), &[addr.to_owned()])
    };
    let link = issue(&mut t, 1, "192.0.2.1:1");
    assert!(link.contains("&n=a%20%E8%9C%82%2B!&a="));
    let p = Link::parse(&link).unwrap();
    let p2 = Link::parse(&issue(&mut t, 2, "192.0.2.2:2")).unwrap();
    assert!(p.secret == p2.secret && p.addresses != p2.addresses);
    assert!(!Ticket::consume(&mut t, &p.secret, 300001));
    let p3 = Link::parse(&issue(&mut t, 300002, "localhost:5")).unwrap();
    assert!(p.secret != p3.secret);
    assert!(Ticket::consume(&mut t, &p3.secret, 300003));
    assert!(!Ticket::consume(&mut t, &p3.secret, 300004));
}
#[tokio::test]
async fn g2_05_09_udp_rebind_and_rediscovery() {
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let b = host(&root, "b");
    let busy = UdpSocket::bind(local()).await.unwrap();
    let addr = busy.local_addr().unwrap();
    let mut first = a.listen(local(), None).await.unwrap();
    let (c, _) = b.join(&a.pair(first.bound).unwrap().0).await.unwrap();
    let old = first.accept().await.unwrap();
    drop(first);
    old.wire.close();
    c.wire.closed().await;
    let mut moved = a.listen(local(), Some(addr.port())).await.unwrap();
    assert_ne!(moved.bound, first_addr(&b));
    let status = moved.discovery.as_mut().unwrap();
    status.changed().await.unwrap();
    assert!(status.borrow().is_err());
    drop(busy);
    timeout(Duration::from_secs(4), status.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(status.borrow().is_ok());
    let new = timeout(Duration::from_secs(7), b.reconnect(c.id, Some(&[addr])))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first_addr(&b), moved.bound);
    assert!(new.generation > c.generation);
    assert_eq!(moved.accept().await.unwrap().id, b.identity().id());
    assert_eq!(first_addr(&host(&root, "b")), moved.bound);
}
fn first_addr(h: &GatewayManager) -> SocketAddr {
    h.devices()[0].addresses[0].parse().unwrap()
}
#[tokio::test]
async fn udp_only_answers_own_id_and_short_queries() {
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let mut rx = discovery::serve(local(), a.identity().id(), 1234);
    rx.changed().await.unwrap();
    let addr = *rx.borrow().as_ref().unwrap();
    let socket = UdpSocket::bind(local()).await.unwrap();
    let mut query = serde_json::to_vec(&json!({"find":a.identity().id()})).unwrap();
    query.resize(257, b' ');
    socket.send_to(&query, addr).await.unwrap();
    socket
        .send_to(br#"{"find":"0123456789abcdef"}"#, addr)
        .await
        .unwrap();
    let mut buf = [0; 512];
    assert!(
        timeout(Duration::from_millis(80), socket.recv(&mut buf))
            .await
            .is_err()
    );
    socket.send_to(&query[..256], addr).await.unwrap();
    let len = timeout(Duration::from_secs(1), socket.recv(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let reply: discovery::Reply = serde_json::from_slice(&buf[..len]).unwrap();
    assert_eq!(reply.here, a.identity().id());
    assert_eq!(reply.port, 1234);
}
#[tokio::test]
async fn no_activation_before_transport_and_revoked_generation() {
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let b = host(&root, "b");
    let mut server = a.listen(local(), None).await.unwrap();
    let (_, _) = b.join(&a.pair(server.bound).unwrap().0).await.unwrap();
    let live = server.accept().await.unwrap();
    let mut hs = Noise::new(b.identity(), Some(&a.identity().public_key)).unwrap();
    let mut socket = TcpStream::connect(server.bound).await.unwrap();
    let hello = hs.write_message(br#"{"v":1}"#).unwrap();
    noise::write_frame(&mut socket, &hello).await.unwrap();
    let msg = noise::read_frame(&mut socket, 4096).await.unwrap();
    hs.read_message(&msg).unwrap();
    assert_eq!(a.online(live.id).unwrap().generation, live.generation);
    assert!(!live.wire.is_closed());
    a.remove(live.id).unwrap();
    assert!(live.wire.is_closed());
    use noise::Transport;
    let msg = hs.finish().unwrap().seal(&[5, 0, 0, 0, 0]).unwrap();
    noise::write_frame(&mut socket, &msg).await.unwrap();
    assert!(server.accept().await.is_err());
    assert!(a.online(live.id).is_none());
    assert!(host(&root, "a").devices().is_empty());
}
#[tokio::test]
async fn simultaneous_dial_uses_raw_keys() {
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let b = host(&root, "b");
    let mut sa = a.listen(local(), None).await.unwrap();
    let mut sb = b.listen(local(), None).await.unwrap();
    let la = a.pair(sa.bound).unwrap().0;
    let lb = b.pair(sb.bound).unwrap().0;
    let (x, y) = tokio::join!(a.join(&lb), b.join(&la));
    x.unwrap();
    y.unwrap();
    sa.accept().await.unwrap();
    sb.accept().await.unwrap();
    tokio::task::yield_now().await;
    let wins = a.identity().public_key < b.identity().public_key;
    assert_eq!(a.online(b.identity().id()).unwrap().dialed, wins);
    assert_ne!(b.online(a.identity().id()).unwrap().dialed, wins);
}
#[tokio::test]
async fn g2_02_slow_stream_cannot_starve_peer_and_last_byte_precedes_end() {
    fn socket<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send>() {}
    socket::<WireStream>();
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let b = host(&root, "b");
    let mut sa = a.listen(local(), None).await.unwrap();
    let (c, _) = b.join(&a.pair(sa.bound).unwrap().0).await.unwrap();
    let d = sa.accept().await.unwrap();
    let mut tx = c.wire.open("agents").unwrap();
    let mut rx = d.wire.accept().await.unwrap();
    let writer = tokio::spawn(async move {
        tx.write_all(&vec![5; WINDOW]).await.unwrap();
        tx.write_all(b"tail").await.unwrap();
        tx.shutdown().await.unwrap();
        let mut v = vec![];
        tx.read_to_end(&mut v).await.unwrap();
        assert_eq!(v, b"ok")
    });
    let mut fast = d.wire.open("agents").unwrap();
    assert_eq!(fast.id, 2);
    fast.write_all(b"go").await.unwrap();
    fast.shutdown().await.unwrap();
    let mut recv = c.wire.accept().await.unwrap();
    let mut v = vec![];
    timeout(Duration::from_secs(2), recv.read_to_end(&mut v))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v, b"go");
    assert!(!writer.is_finished());
    let mut got = vec![];
    timeout(Duration::from_secs(3), rx.read_to_end(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.len(), WINDOW + 4);
    assert_eq!(&got[WINDOW..], b"tail");
    rx.write_all(b"ok").await.unwrap();
    rx.shutdown().await.unwrap();
    writer.await.unwrap();
}
#[tokio::test]
async fn replacement_survives_stale_close_and_restarts_by_static_key() {
    let root = tempfile::tempdir().unwrap();
    let a = host(&root, "a");
    let b = host(&root, "b");
    let mut server = a.listen(local(), None).await.unwrap();
    let (first, _) = b.join(&a.pair(server.bound).unwrap().0).await.unwrap();
    let old = server.accept().await.unwrap();
    let restored = host(&root, "b");
    assert_eq!(restored.identity().id(), b.identity().id());
    let second = restored.reconnect(first.id, None).await.unwrap();
    let live = server.accept().await.unwrap();
    old.wire.closed().await;
    tokio::task::yield_now().await;
    assert!(old.generation < live.generation);
    assert_eq!(a.online(old.id).unwrap().generation, live.generation);
    assert!(!second.wire.is_closed());
    a.remove(live.id).unwrap();
    second.wire.closed().await;
    let mut changes = restored.maintain(first.id);
    let e = timeout(Duration::from_secs(3), changes.recv())
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert_eq!(e.to_string(), "unknown");
    assert!(changes.recv().await.is_none());
    assert!(restored.devices().is_empty());
}
#[test]
fn identity_preserves_unknown_properties_and_rejects_mismatched_keys() {
    use dsh_protocol::identity::Identity;
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    let id = Identity::load_or_create(root.path(), "name".into()).unwrap();
    let path = root.path().join("identity.json");
    let mut value = serde_json::to_value(&id).unwrap();
    value["future"] = json!({"extra":42});
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let id2 = Identity::load_or_create(root.path(), "name".into()).unwrap();
    assert_eq!(id.id(), id2.id());
    assert!(serde_json::to_value(&id2).unwrap() == value);
    value["publicKey"] = json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(Identity::load_or_create(root.path(), "name".into()).is_err());
}
