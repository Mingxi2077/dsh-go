//! One demultiplexed, authenticated Wire v1 stream. The gateway owns the
//! connection, stream IDs and Noise transport. No TCP socket is created here.
use dsh_protocol::wire::{CHUNK, Frame, Kind, WINDOW};
use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll, Waker},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::mpsc::UnboundedSender,
};

struct State {
    input: VecDeque<u8>,
    credit: usize,
    owed: usize,
    eof: bool,
    disconnected: bool,
    reset: Option<String>,
    reader: Option<Waker>,
    writer: Option<Waker>,
}
impl State {
    fn reset(&mut self, message: String) {
        self.reset = Some(message);
        if let Some(w) = self.reader.take() {
            w.wake()
        }
        if let Some(w) = self.writer.take() {
            w.wake()
        }
    }
    fn check(&self) -> io::Result<()> {
        if let Some(e) = &self.reset {
            return Err(io::Error::new(io::ErrorKind::ConnectionReset, e.clone()));
        }
        Ok(())
    }
}
pub struct WireIo {
    id: u32,
    tx: UnboundedSender<Frame>,
    state: Arc<Mutex<State>>,
    finished: bool,
}
/// The gateway keeps this half in its stream table. Dropping it revokes the
/// stream, including an upgraded WebSocket blocked waiting for credit.
pub struct WireIngress {
    id: u32,
    state: Weak<Mutex<State>>,
}
impl WireIo {
    pub fn new(id: u32, tx: UnboundedSender<Frame>) -> (Self, WireIngress) {
        let state = Arc::new(Mutex::new(State {
            input: VecDeque::new(),
            credit: WINDOW,
            owed: 0,
            eof: false,
            disconnected: false,
            reset: None,
            reader: None,
            writer: None,
        }));
        let ingress = WireIngress {
            id,
            state: Arc::downgrade(&state),
        };
        (
            Self {
                id,
                tx,
                state,
                finished: false,
            },
            ingress,
        )
    }
    fn send(&self, kind: Kind, content: Vec<u8>) -> io::Result<()> {
        self.tx
            .send(Frame {
                stream: self.id,
                kind,
                content,
            })
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    }
}
impl WireIngress {
    pub fn is_closed(&self) -> bool {
        self.state.strong_count() == 0
    }
    pub fn accept(&self, frame: Frame) -> io::Result<()> {
        if frame.stream != self.id {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "wrong stream"));
        }
        let Some(state) = self.state.upgrade() else {
            return Ok(());
        };
        let mut s = state.lock().expect("state lock poisoned");
        s.check()?;
        match frame.kind {
            Kind::Data => {
                if s.eof || frame.content.len() > WINDOW - s.input.len() - s.owed {
                    s.reset("credit exceeded or data after end".into());
                    return s.check();
                }
                s.input.extend(frame.content);
                if let Some(w) = s.reader.take() {
                    w.wake()
                }
            }
            Kind::Credit => {
                let n = u32::from_be_bytes(
                    frame
                        .content
                        .try_into()
                        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad credit"))?,
                ) as usize;
                if n > WINDOW - s.credit {
                    s.reset("excess credit".into());
                    return s.check();
                }
                s.credit += n;
                if let Some(w) = s.writer.take() {
                    w.wake()
                }
            }
            Kind::End => {
                s.eof = true;
                if let Some(w) = s.reader.take() {
                    w.wake()
                }
            }
            Kind::Reset => s.reset(String::from_utf8_lossy(&frame.content).into_owned()),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a stream frame",
                ));
            }
        }
        Ok(())
    }
}
impl Drop for WireIngress {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut s = state.lock().expect("state lock poisoned");
            s.disconnected = true;
            if !s.eof && s.reset.is_none() {
                s.reset("connection closed".into());
            } else if let Some(w) = s.writer.take() {
                w.wake()
            }
        }
    }
}
impl AsyncRead for WireIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut s = self.state.lock().expect("state lock poisoned");
        s.check()?;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if s.input.is_empty() {
            if s.eof {
                return Poll::Ready(Ok(()));
            }
            s.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let count = buf.remaining().min(s.input.len());
        let (a, b) = s.input.as_slices();
        let first = count.min(a.len());
        buf.put_slice(&a[..first]);
        buf.put_slice(&b[..count - first]);
        s.input.drain(..count);
        s.owed += count;
        if !s.eof && (s.input.is_empty() || s.owed >= WINDOW / 4) {
            self.send(Kind::Credit, (s.owed as u32).to_be_bytes().to_vec())?;
            s.owed = 0;
        }
        Poll::Ready(Ok(()))
    }
}
impl AsyncWrite for WireIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.finished {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let mut s = self.state.lock().expect("state lock poisoned");
        s.check()?;
        if s.disconnected {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if s.credit == 0 && !buf.is_empty() {
            s.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = buf.len().min(s.credit).min(CHUNK);
        if n != 0 {
            self.send(Kind::Data, buf[..n].to_vec())?;
            s.credit -= n;
        }
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.state.lock().expect("state lock poisoned").check())
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.state.lock().expect("state lock poisoned").check()?;
        if !self.finished {
            self.send(Kind::End, vec![])?;
            self.finished = true;
        }
        Poll::Ready(Ok(()))
    }
}
impl Drop for WireIo {
    fn drop(&mut self) {
        if !self.finished
            && self
                .state
                .lock()
                .expect("state lock poisoned")
                .reset
                .is_none()
        {
            let _ = self.send(Kind::Reset, b"closed".to_vec());
        }
    }
}
