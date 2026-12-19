use std::io;

pub const WINDOW: usize = 256 * 1024;
pub const CHUNK: usize = 16 * 1024;
pub const STREAMS: usize = 256;
pub const HEADER: usize = 5;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Open = 0,
    Data = 1,
    End = 2,
    Reset = 3,
    Credit = 4,
    Ping = 5,
    Pong = 6,
}
/// Decrypted header is u8 kind + big-endian u32 stream. Outer length is u16 BE.
pub struct Frame {
    pub kind: Kind,
    pub stream: u32,
    pub content: Vec<u8>,
}
use crate::{
    invalid,
    noise::{self, Session, Transport},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::{Notify, watch},
    time::Instant,
};

pub const BUFFER_LIMIT: usize = 1024 * 1024;
pub const PING_AFTER: Duration = Duration::from_secs(15);
pub const TIMEOUT: Duration = Duration::from_secs(45);
impl Frame {
    pub fn new(kind: Kind, stream: u32, content: Vec<u8>) -> Self {
        Self {
            kind,
            stream,
            content,
        }
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(HEADER + self.content.len());
        data.push(self.kind as u8);
        data.extend(self.stream.to_be_bytes());
        data.extend(&self.content);
        data
    }
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < HEADER {
            return Err(invalid("short wire header"));
        }
        use Kind::*;
        let kind = *[Open, Data, End, Reset, Credit, Ping, Pong]
            .get(bytes[0] as usize)
            .ok_or_else(|| invalid("bad opcode"))?;
        Ok(Self::new(
            kind,
            u32::from_be_bytes(bytes[1..5].try_into().expect("four-byte frame id")),
            bytes[5..].to_vec(),
        ))
    }
}
fn wake(slot: &mut Option<Waker>) {
    if let Some(w) = slot.take() {
        w.wake()
    }
}
#[derive(Default)]
struct Channel {
    input: VecDeque<u8>,
    credit: usize,
    owed: usize,
    remote_end: bool,
    local_end: bool,
    reader: Option<Waker>,
    writer: Option<Waker>,
    pending: bool,
    reset: Arc<OnceLock<String>>,
}
struct State {
    channels: HashMap<u32, Channel>,
    incoming: VecDeque<(u32, String)>,
    queue: VecDeque<Frame>,
    next: u32,
    last: Instant,
    pinged: bool,
    closed: bool,
}
struct Shared {
    state: Mutex<State>,
    ready: Notify,
    accept: Notify,
    stop: watch::Sender<bool>,
}
impl Shared {
    fn enqueue(&self, s: &mut State, f: Frame) {
        s.queue.push_back(f);
        self.ready.notify_one();
    }
    fn remove(&self, s: &mut State, id: u32, reason: String, send: bool) {
        if let Some(mut ch) = s.channels.remove(&id) {
            s.incoming.retain(|(i, _)| *i != id);
            // If OPEN hasn't reached the writer yet the peer knows nothing of this stream.
            let mut unopened = false;
            s.queue.retain(|f| {
                unopened |= f.stream == id && f.kind == Kind::Open;
                f.stream != id
            });
            if send && !s.closed && !unopened {
                self.enqueue(s, Frame::new(Kind::Reset, id, reason.as_bytes().to_vec()));
            }
            let _ = ch.reset.set(reason);
            wake(&mut ch.reader);
            wake(&mut ch.writer);
        }
    }
    fn close(&self, reason: String) {
        let mut s = self.state.lock().expect("state lock poisoned");
        if s.closed {
            return;
        }
        s.closed = true;
        s.queue.clear();
        while let Some((id, _)) = s.incoming.pop_front() {
            s.channels.remove(&id);
        }
        for ch in s.channels.values_mut() {
            let _ = ch.reset.set(reason.clone());
            wake(&mut ch.reader);
            wake(&mut ch.writer);
        }
        self.stop.send_replace(true);
        self.accept.notify_waiters();
        self.ready.notify_one();
    }
    fn handle(&self, f: Frame) -> io::Result<()> {
        let mut s = self.state.lock().expect("state lock poisoned");
        if s.closed {
            return Err(closed());
        }
        s.last = Instant::now();
        s.pinged = false;
        let id = f.stream;
        if s.queue.len() > STREAMS * 6 {
            return Err(invalid("wire control queue full"));
        }
        match f.kind {
            Kind::Ping => self.enqueue(&mut s, Frame::new(Kind::Pong, 0, vec![])),
            Kind::Pong => (),
            Kind::Open => {
                let service = serde_json::from_slice::<Value>(&f.content)
                    .ok()
                    .and_then(|v| v["service"].as_str().map(str::to_owned));
                if let Some(service) = service
                    && id != 0
                    && id % 2 != s.next % 2
                    && !s.channels.contains_key(&id)
                    && s.channels.len() < STREAMS
                {
                    s.channels.insert(
                        id,
                        Channel {
                            credit: WINDOW,
                            ..Default::default()
                        },
                    );
                    s.incoming.push_back((id, service));
                    self.accept.notify_one();
                } else {
                    self.enqueue(&mut s, Frame::new(Kind::Reset, id, b"refused".to_vec()));
                }
            }
            Kind::Reset => self.remove(
                &mut s,
                id,
                String::from_utf8_lossy(&f.content).into_owned(),
                false,
            ),
            kind => {
                let Some(ch) = s.channels.get_mut(&id) else {
                    return Ok(());
                };
                match kind {
                    Kind::Data => {
                        let held = ch.input.len() + f.content.len();
                        if ch.remote_end || held > BUFFER_LIMIT || held + ch.owed > WINDOW {
                            self.remove(&mut s, id, "credit exceeded".into(), true);
                        } else {
                            ch.input.extend(f.content);
                            wake(&mut ch.reader);
                        }
                    }
                    Kind::End => {
                        ch.remote_end = true;
                        wake(&mut ch.reader);
                    }
                    Kind::Credit if f.content.len() == 4 => {
                        ch.credit = (ch.credit
                            + u32::from_be_bytes(f.content.try_into().expect("four-byte credit"))
                                as usize)
                            .min(WINDOW);
                        wake(&mut ch.writer);
                    }
                    _ => (),
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Wire(Arc<Shared>);
pub struct WireStream {
    pub id: u32,
    pub service: String,
    shared: Arc<Shared>,
    reset: Arc<OnceLock<String>>,
}
fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "wire closed")
}
impl Wire {
    fn empty(initiator: bool) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                channels: HashMap::new(),
                incoming: VecDeque::new(),
                queue: VecDeque::new(),
                next: if initiator { 1 } else { 2 },
                last: Instant::now(),
                pinged: false,
                closed: false,
            }),
            ready: Notify::new(),
            accept: Notify::new(),
            stop: watch::channel(false).0,
        }))
    }
    pub fn start(
        socket: TcpStream,
        session: Session,
        initiator: bool,
        first: Option<Frame>,
    ) -> io::Result<Self> {
        let wire = Self::empty(initiator);
        if let Some(f) = first {
            wire.0.handle(f)?;
        }
        let run = wire.clone();
        tokio::spawn(async move {
            let result = run.drive(socket, session).await;
            run.0.close(
                result
                    .err()
                    .map_or_else(|| "closed".into(), |e| e.to_string()),
            );
        });
        Ok(wire)
    }
    pub fn close(&self) {
        self.0.close("closed".into());
    }
    pub fn is_closed(&self) -> bool {
        *self.0.stop.borrow()
    }
    pub async fn closed(&self) {
        let mut rx = self.0.stop.subscribe();
        let _ = rx.wait_for(|b| *b).await;
    }
    pub fn stream_count(&self) -> usize {
        self.0
            .state
            .lock()
            .expect("state lock poisoned")
            .channels
            .len()
    }
    pub fn open(&self, service: &str) -> io::Result<WireStream> {
        let mut s = self.0.state.lock().expect("state lock poisoned");
        if s.closed {
            return Err(closed());
        }
        let content = serde_json::to_vec(&json!({"service":service}))?;
        if content.len() > noise::MAX_MESSAGE - 16 - HEADER
            || s.channels.len() >= STREAMS
            || s.queue.len() >= STREAMS * 6
        {
            return Err(invalid("open limit"));
        }
        let id = s.next;
        s.next = id
            .checked_add(2)
            .ok_or_else(|| invalid("stream ids exhausted"))?;
        let ch = Channel {
            credit: WINDOW,
            ..Default::default()
        };
        let reset = ch.reset.clone();
        s.channels.insert(id, ch);
        self.0.enqueue(&mut s, Frame::new(Kind::Open, id, content));
        Ok(WireStream {
            id,
            service: service.into(),
            shared: self.0.clone(),
            reset,
        })
    }
    pub async fn accept(&self) -> io::Result<WireStream> {
        loop {
            let wait = self.0.accept.notified();
            {
                let mut s = self.0.state.lock().expect("state lock poisoned");
                if let Some((id, service)) = s.incoming.pop_front() {
                    return Ok(WireStream {
                        id,
                        service,
                        shared: self.0.clone(),
                        reset: s.channels[&id].reset.clone(),
                    });
                }
                if s.closed {
                    return Err(closed());
                }
            }
            tokio::select! {
                _ = wait => (),
                _ = self.closed() => return Err(closed()),
            }
        }
    }
    async fn drive(&self, socket: TcpStream, session: Session) -> io::Result<()> {
        let (mut rx, mut tx) = socket.into_split();
        let cipher = Mutex::new(session);
        let read = async {
            loop {
                let msg = noise::read_frame(&mut rx, noise::MAX_MESSAGE).await?;
                let plain = cipher.lock().expect("cipher lock poisoned").open(&msg)?;
                self.0.handle(Frame::decode(&plain)?)?;
            }
        };
        let write = async {
            loop {
                let next = {
                    let mut s = self.0.state.lock().expect("state lock poisoned");
                    s.queue.pop_front().map(|f| {
                        let token = s.channels.get(&f.stream).map(|c| c.reset.clone());
                        (f, token)
                    })
                };
                let Some((f, token)) = next else {
                    self.0.ready.notified().await;
                    continue;
                };
                let sealed = cipher
                    .lock()
                    .expect("cipher lock poisoned")
                    .seal(&f.encode())?;
                noise::write_frame(&mut tx, &sealed).await?;
                if matches!(f.kind, Kind::Data | Kind::End)
                    && let Some(ch) = self
                        .0
                        .state
                        .lock()
                        .expect("state lock poisoned")
                        .channels
                        .get_mut(&f.stream)
                    && token.is_some_and(|t| Arc::ptr_eq(&t, &ch.reset))
                {
                    ch.pending = false;
                    wake(&mut ch.writer);
                }
            }
        };
        let heartbeat = async {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                self.tick(Instant::now())?;
            }
        };
        tokio::select! {
            r = read => r,
            r = write => r,
            r = heartbeat => r,
            _ = self.closed() => Ok(()),
        }
    }
    fn tick(&self, now: Instant) -> io::Result<()> {
        let mut s = self.0.state.lock().expect("state lock poisoned");
        let quiet = now.saturating_duration_since(s.last);
        if quiet >= TIMEOUT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if !s.pinged && quiet >= PING_AFTER {
            s.pinged = true;
            self.0.enqueue(&mut s, Frame::new(Kind::Ping, 0, vec![]));
        }
        Ok(())
    }
}
impl WireStream {
    fn channel<'a>(&self, s: &'a mut State) -> io::Result<&'a mut Channel> {
        s.channels
            .get_mut(&self.id)
            .filter(|c| Arc::ptr_eq(&self.reset, &c.reset))
            .ok_or_else(|| self.error())
    }
    fn error(&self) -> io::Error {
        self.reset.get().map_or_else(closed, |e| {
            io::Error::new(io::ErrorKind::ConnectionReset, e.clone())
        })
    }
    /// While opening a service the write half is idle, so reuse its single wake slot.
    pub async fn cancelled(&self) {
        std::future::poll_fn(|cx| {
            let Ok(mut state) = self.shared.state.lock() else {
                return Poll::Ready(());
            };
            if self.reset.get().is_none()
                && let Ok(ch) = self.channel(&mut state)
            {
                ch.writer = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await
    }
    pub fn reset(&self, reason: &str) {
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        if self.channel(&mut s).is_ok() {
            self.shared.remove(&mut s, self.id, reason.into(), true);
        }
    }
}
impl Drop for WireStream {
    fn drop(&mut self) {
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        if let Ok(ch) = self.channel(&mut s) {
            let cancel = !(ch.local_end && ch.remote_end && !ch.pending);
            self.shared.remove(&mut s, self.id, "closed".into(), cancel);
        }
    }
}
impl AsyncRead for WireStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        let ch = self.channel(&mut s)?;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if ch.input.is_empty() {
            if ch.remote_end {
                return Poll::Ready(Ok(()));
            }
            if s.closed {
                return Poll::Ready(Err(self.error()));
            }
            let ch = self.channel(&mut s)?;
            ch.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = buf.remaining().min(ch.input.len());
        let (a, b) = ch.input.as_slices();
        let first = n.min(a.len());
        buf.put_slice(&a[..first]);
        buf.put_slice(&b[..n - first]);
        ch.input.drain(..n);
        ch.owed += n;
        if !ch.remote_end && (ch.owed >= WINDOW / 4 || ch.input.is_empty()) {
            let owed = std::mem::take(&mut ch.owed) as u32;
            if let Some(f) = s
                .queue
                .iter_mut()
                .rev()
                .find(|f| f.stream == self.id && f.kind == Kind::Credit)
            {
                let sum =
                    u32::from_be_bytes(f.content[..].try_into().expect("four-byte stream value"))
                        + owed;
                f.content = sum.to_be_bytes().to_vec();
            } else {
                self.shared.enqueue(
                    &mut s,
                    Frame::new(Kind::Credit, self.id, owed.to_be_bytes().to_vec()),
                );
            }
        }
        Poll::Ready(Ok(()))
    }
}
impl AsyncWrite for WireStream {
    // One outstanding chunk per stream. A woken writer rejoins at the tail.
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        if s.closed {
            return Poll::Ready(Err(self.error()));
        }
        let ch = self.channel(&mut s)?;
        if ch.local_end {
            return Poll::Ready(Err(closed()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if ch.pending || ch.credit == 0 {
            ch.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = CHUNK.min(ch.credit).min(data.len());
        ch.credit -= n;
        ch.pending = true;
        self.shared
            .enqueue(&mut s, Frame::new(Kind::Data, self.id, data[..n].to_vec()));
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        if s.closed {
            return Poll::Ready(Err(self.error()));
        }
        let ch = self.channel(&mut s)?;
        if ch.pending {
            ch.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        std::task::ready!(self.as_mut().poll_flush(cx))?;
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        let ch = self.channel(&mut s)?;
        if ch.local_end {
            return Poll::Ready(Ok(()));
        }
        ch.local_end = true;
        ch.pending = true;
        ch.writer = Some(cx.waker().clone());
        self.shared
            .enqueue(&mut s, Frame::new(Kind::End, self.id, vec![]));
        Poll::Pending
    }
}

/// Unlike a generic I/O split, abandoning this reader cancels its blocked writer
/// immediately. A reader that consumed END may still leave a response to write.
pub struct WireReader {
    half: tokio::io::ReadHalf<WireStream>,
    shared: Arc<Shared>,
    id: u32,
    reset: Arc<OnceLock<String>>,
}
impl WireStream {
    pub fn into_split(self) -> (WireReader, tokio::io::WriteHalf<Self>) {
        let shared = self.shared.clone();
        let id = self.id;
        let reset = self.reset.clone();
        let (half, writer) = tokio::io::split(self);
        (
            WireReader {
                half,
                shared,
                id,
                reset,
            },
            writer,
        )
    }
}
impl AsyncRead for WireReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.half).poll_read(cx, buf)
    }
}
impl Drop for WireReader {
    fn drop(&mut self) {
        let mut s = self.shared.state.lock().expect("state lock poisoned");
        if s.channels.get(&self.id).is_some_and(|ch| {
            Arc::ptr_eq(&ch.reset, &self.reset) && (!ch.remote_end || !ch.input.is_empty())
        }) {
            self.shared
                .remove(&mut s, self.id, "reader cancelled".into(), true);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[test]
    fn heartbeat_deadlines() {
        let w = Wire::empty(true);
        let start = w.0.state.lock().unwrap().last;
        w.tick(start + Duration::from_secs(14)).unwrap();
        assert!(w.0.state.lock().unwrap().queue.is_empty());
        w.tick(start + Duration::from_secs(15)).unwrap();
        w.tick(start + Duration::from_secs(44)).unwrap();
        let ping = w.0.state.lock().unwrap().queue.pop_front().unwrap();
        assert_eq!(ping.encode(), [5, 0, 0, 0, 0]);
        assert!(w.0.state.lock().unwrap().queue.is_empty());
        assert_eq!(
            w.tick(start + Duration::from_secs(45)).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        w.0.handle(Frame::new(Kind::Pong, 0, vec![])).unwrap();
        assert!(!w.0.state.lock().unwrap().pinged);
    }
    #[tokio::test]
    async fn reset_during_endpoint_lookup_cancels_connect() -> io::Result<()> {
        let w = Wire::empty(true);
        let stream = w.open("dsh")?;
        let reset = stream.cancelled();
        tokio::pin!(reset);
        tokio::select! { biased; _ = &mut reset => panic!("live stream"), _ = tokio::task::yield_now() => () }
        w.0.handle(Frame::new(Kind::Reset, stream.id, vec![]))?;
        tokio::time::timeout(Duration::from_secs(1), reset).await?;
        Ok(())
    }
    #[tokio::test]
    async fn g2_06_reset_cancels_drain_only_one_stream() {
        for wake_first in [false, true] {
            let w = Wire::empty(true);
            let mut s = w.open("agents").unwrap();
            let mut other = w.open("agents").unwrap();
            s.write_all(b"stalled").await.unwrap();
            assert!(
                Pin::new(&mut s)
                    .poll_flush(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            if wake_first {
                let mut st = w.0.state.lock().unwrap();
                let c = st.channels.get_mut(&s.id).unwrap();
                c.pending = false;
                wake(&mut c.writer);
            }
            w.0.handle(Frame::new(Kind::Reset, s.id, b"reset".to_vec()))
                .unwrap();
            assert!(s.flush().await.is_err());
            other.write_all(b"ok").await.unwrap();
            assert_eq!(w.stream_count(), 1);
            assert_eq!(
                w.0.state
                    .lock()
                    .unwrap()
                    .queue
                    .iter()
                    .filter(|f| f.kind == Kind::Data)
                    .count(),
                1
            );
        }
    }
    #[tokio::test]
    async fn g2_12_credit_wake_then_reset() {
        let w = Wire::empty(true);
        let mut s = w.open("agents").unwrap();
        let id = s.id;
        for _ in 0..16 {
            w.0.state
                .lock()
                .unwrap()
                .channels
                .get_mut(&id)
                .unwrap()
                .credit = 0;
            assert!(
                Pin::new(&mut s)
                    .poll_write(&mut Context::from_waker(Waker::noop()), b"x")
                    .is_pending()
            );
            w.0.handle(Frame::new(Kind::Credit, id, 1u32.to_be_bytes().to_vec()))
                .unwrap();
            assert!(w.0.state.lock().unwrap().channels[&id].writer.is_none());
        }
        w.0.handle(Frame::new(Kind::Reset, id, vec![])).unwrap();
        assert!(s.write_all(b"x").await.is_err());
        assert_eq!(w.stream_count(), 0);
    }
    #[tokio::test]
    async fn g2_03_drop_reader_wakes_writer() {
        let w = Wire::empty(true);
        let s = w.open("agents").unwrap();
        let id = s.id;
        w.0.state
            .lock()
            .unwrap()
            .channels
            .get_mut(&id)
            .unwrap()
            .credit = 0;
        let (rx, mut tx) = s.into_split();
        let write = tokio::spawn(async move { tx.write_all(b"blocked").await });
        tokio::task::yield_now().await;
        assert!(!write.is_finished());
        drop(rx);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), write)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert_eq!(w.stream_count(), 0);
    }
    #[tokio::test]
    async fn g2_02_eof_drains_tail() {
        let w = Wire::empty(false);
        let mut s = w.open("agents").unwrap();
        assert_eq!(s.id, 2);
        for _ in 0..WINDOW / CHUNK {
            w.0.handle(Frame::new(Kind::Data, s.id, vec![17; CHUNK]))
                .unwrap();
        }
        w.0.handle(Frame::new(Kind::End, s.id, vec![])).unwrap();
        let mut data = vec![];
        s.read_to_end(&mut data).await.unwrap();
        assert_eq!(data, vec![17; WINDOW]);
        s.write_all(b"response").await.unwrap();
    }
    #[tokio::test]
    async fn refuses_wrong_parity_and_credit_overrun() {
        let w = Wire::empty(true);
        w.0.handle(Frame::new(
            Kind::Open,
            3,
            br#"{"service":"agents"}"#.to_vec(),
        ))
        .unwrap();
        assert_eq!(w.stream_count(), 0);
        let s = w.open("agents").unwrap();
        for _ in 0..=WINDOW / CHUNK {
            w.0.handle(Frame::new(Kind::Data, s.id, vec![1; CHUNK]))
                .unwrap();
        }
        assert_eq!(w.stream_count(), 0);
    }
}
