use std::io;

pub const PROTOCOL: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
pub const PROLOGUE: &[u8] = b"dsh-go-gateway/1";
pub const MAX_MESSAGE: usize = 65535;
pub trait Handshake {
    type Session: Transport;
    fn write_message(&mut self, payload: &[u8]) -> io::Result<Vec<u8>>;
    fn read_message(&mut self, message: &[u8]) -> io::Result<Vec<u8>>;
    fn finish(self) -> io::Result<Self::Session>;
}
pub trait Transport {
    fn remote_public_key(&self) -> &[u8; 32];
    fn seal(&mut self, plaintext: &[u8]) -> io::Result<Vec<u8>>;
    fn open(&mut self, message: &[u8]) -> io::Result<Vec<u8>>;
}
use crate::{identity::Identity, invalid};
use curve25519_dalek::montgomery::MontgomeryPoint;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub const MAX_HANDSHAKE: usize = 4096;
pub const MAX_HELLO: usize = 1024;

pub struct Noise(snow::HandshakeState);
pub struct Session {
    inner: snow::TransportState,
    remote: [u8; 32],
}
fn valid(key: &[u8; 32]) -> io::Result<()> {
    if MontgomeryPoint(*key).mul_clamped([0; 32]).to_bytes() == [0; 32] {
        return Err(invalid("low-order public key"));
    }
    Ok(())
}
impl Noise {
    pub fn new(identity: &Identity, remote: Option<&[u8; 32]>) -> io::Result<Self> {
        let b = snow::Builder::new(PROTOCOL.parse().map_err(io::Error::other)?)
            .prologue(PROLOGUE)
            .map_err(io::Error::other)?
            .local_private_key(&identity.private_key)
            .map_err(io::Error::other)?;
        Ok(Self(
            match remote {
                Some(key) => {
                    valid(key)?;
                    b.remote_public_key(key)
                        .map_err(io::Error::other)?
                        .build_initiator()
                }
                None => b.build_responder(),
            }
            .map_err(io::Error::other)?,
        ))
    }
    pub fn remote(&self) -> io::Result<[u8; 32]> {
        self.0
            .get_remote_static()
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| invalid("no remote key"))
    }
}
impl Handshake for Noise {
    type Session = Session;
    fn write_message(&mut self, payload: &[u8]) -> io::Result<Vec<u8>> {
        let mut msg = vec![0; MAX_HANDSHAKE];
        let n = self
            .0
            .write_message(payload, &mut msg)
            .map_err(io::Error::other)?;
        msg.truncate(n);
        Ok(msg)
    }
    fn read_message(&mut self, message: &[u8]) -> io::Result<Vec<u8>> {
        if !(32..=MAX_HANDSHAKE).contains(&message.len()) {
            return Err(invalid("bad handshake size"));
        }
        valid(message[..32].try_into().expect("checked 32-byte prefix"))?;
        let mut payload = vec![0; MAX_HANDSHAKE];
        let n = self
            .0
            .read_message(message, &mut payload)
            .map_err(io::Error::other)?;
        valid(&self.remote()?)?;
        payload.truncate(n);
        Ok(payload)
    }
    fn finish(self) -> io::Result<Session> {
        Ok(Session {
            remote: self.remote()?,
            inner: self.0.into_transport_mode().map_err(io::Error::other)?,
        })
    }
}
impl Transport for Session {
    fn remote_public_key(&self) -> &[u8; 32] {
        &self.remote
    }
    fn seal(&mut self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        if plaintext.len() > MAX_MESSAGE - 16 {
            return Err(invalid("message too large"));
        }
        let mut sealed = vec![0; plaintext.len() + 16];
        self.inner
            .write_message(plaintext, &mut sealed)
            .map_err(io::Error::other)?;
        Ok(sealed)
    }
    fn open(&mut self, message: &[u8]) -> io::Result<Vec<u8>> {
        if !(16..=MAX_MESSAGE).contains(&message.len()) {
            return Err(invalid("message size"));
        }
        let mut plain = vec![0; message.len()];
        let len = self
            .inner
            .read_message(message, &mut plain)
            .map_err(io::Error::other)?;
        plain.truncate(len);
        Ok(plain)
    }
}
pub async fn read_frame(r: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let n = r.read_u16().await? as usize;
    if n == 0 || n > limit {
        return Err(invalid("message size"));
    }
    let mut buf = vec![0; n];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}
pub async fn write_frame(w: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_MESSAGE {
        return Err(invalid("message size"));
    }
    let mut buf = Vec::with_capacity(2 + bytes.len());
    buf.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    buf.extend_from_slice(bytes);
    w.write_all(&buf).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discovery::{Query, Reply},
        identity::{key, public_key_of},
        pair::Link,
        wire::Frame,
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    use dsh_types::GatewayDeviceId;
    use serde_json::Value;
    fn bytes(v: &Value) -> Vec<u8> {
        B64.decode(v.as_str().unwrap()).unwrap()
    }
    fn handshake(v: &Value, side: &str) -> Noise {
        let private = key::decode(v["staticKeys"][side]["privateKey"].as_str().unwrap()).unwrap();
        let public = public_key_of(private);
        assert_eq!(B64.encode(public), v["staticKeys"][side]["publicKey"]);
        if !v["ids"].is_null() {
            assert_eq!(
                GatewayDeviceId::from_public_key(&public).to_string(),
                v["ids"][side]
            );
        }
        let ephemeral = bytes(&v["ephemeralPrivateKeys"][side]);
        let prologue = bytes(&v["prologue"]["bytes"]);
        let b = snow::Builder::new(PROTOCOL.parse().unwrap())
            .local_private_key(&private)
            .unwrap()
            .prologue(&prologue)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&ephemeral);
        Noise(
            if side == "initiator" {
                b.remote_public_key(&bytes(&v["staticKeys"]["responder"]["publicKey"]))
                    .unwrap()
                    .build_initiator()
            } else {
                b.build_responder()
            }
            .unwrap(),
        )
    }
    async fn check_frame(msg: &[u8], hex: &Value) {
        let mut out = vec![];
        write_frame(&mut out, msg).await.unwrap();
        let actual: String = out.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(actual, *hex);
        assert_eq!(read_frame(&mut &out[..], MAX_MESSAGE).await.unwrap(), msg);
    }
    async fn vectors(v: &Value, hs: &Value, gateway: bool) {
        let mut a = handshake(v, "initiator");
        let mut b = handshake(v, "responder");
        for i in 1..=2 {
            let (tx, rx, name) = if i == 1 {
                (&mut a, &mut b, "hello")
            } else {
                (&mut b, &mut a, "reply")
            };
            let m = &hs[format!("message{i}")];
            let payload = if gateway {
                hs[name].as_str().unwrap().as_bytes().to_vec()
            } else {
                bytes(&m["payload"])
            };
            let msg = tx.write_message(&payload).unwrap();
            assert_eq!(msg, bytes(if gateway { m } else { &m["message"] }));
            assert_eq!(rx.read_message(&msg).unwrap(), payload);
            if gateway {
                check_frame(&msg, &hs[format!("framed{i}")]).await;
            }
        }
        if gateway && hs["name"] != "paired" {
            return;
        }
        let mut a = a.finish().unwrap();
        let mut b = b.finish().unwrap();
        for v in v["transport"].as_array().unwrap() {
            let (tx, rx) = if v["sender"] == "initiator" {
                (&mut a, &mut b)
            } else {
                (&mut b, &mut a)
            };
            let plain = bytes(&v["plaintext"]);
            let sealed = tx.seal(&plain).unwrap();
            assert_eq!(sealed, bytes(&v["ciphertext"]));
            if gateway {
                assert_eq!(Frame::decode(&plain).unwrap().encode(), plain);
                check_frame(&sealed, &v["framed"]).await;
            }
            let mut bad = sealed.clone();
            bad[0] ^= 1;
            assert!(rx.open(&bad).is_err());
            assert_eq!(rx.open(&sealed).unwrap(), plain);
            assert!(rx.open(&sealed).is_err());
        }
        assert!(a.seal(&vec![0; MAX_MESSAGE - 15]).is_err());
        let msg = a.seal(&vec![1; MAX_MESSAGE - 16]).unwrap();
        assert_eq!(msg.len(), 65535);
        assert_eq!(b.open(&msg).unwrap().len(), 65519);
    }
    #[tokio::test]
    async fn golden_ik() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../fixtures/noise-ik.json")).unwrap();
        for v in fixture["vectors"].as_array().unwrap() {
            vectors(v, &v["handshake"], false).await;
        }
    }
    #[tokio::test]
    async fn golden_gateway_all_opcodes() {
        let v: Value =
            serde_json::from_str(include_str!("../../../../tests/fixtures/gateway/v1.json"))
                .unwrap();
        assert_eq!(PROLOGUE, bytes(&v["prologue"]["bytes"]));
        for hs in v["handshakes"].as_array().unwrap() {
            vectors(&v, hs, true).await;
        }
        let link = Link::parse(v["link"]["text"].as_str().unwrap()).unwrap();
        let id = GatewayDeviceId::from_public_key(&link.public_key);
        assert_eq!(
            serde_json::to_string(&Query { dshgo: 1, find: id }).unwrap(),
            v["discovery"]["find"]
        );
        assert_eq!(
            serde_json::to_string(&Reply {
                dshgo: 1,
                here: id,
                port: 47200
            })
            .unwrap(),
            v["discovery"]["here"]
        );
    }
    #[tokio::test]
    async fn frame_bounds() {
        assert!(read_frame(&mut &[0, 0][..], MAX_MESSAGE).await.is_err());
        assert!(read_frame(&mut &[16, 1][..], MAX_HANDSHAKE).await.is_err());
        assert!(valid(&[0; 32]).is_err());
        let mut p = [0; 32];
        p[0] = 1;
        assert!(valid(&p).is_err());
    }
}
