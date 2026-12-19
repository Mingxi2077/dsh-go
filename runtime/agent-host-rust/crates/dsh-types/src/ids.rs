use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GatewayDeviceId([u8; 8]);

impl GatewayDeviceId {
    pub fn from_public_key(key: &[u8; 32]) -> Self {
        Self(
            Sha256::digest(key)[..8]
                .try_into()
                .expect("eight-byte digest prefix"),
        )
    }
}
impl FromStr for GatewayDeviceId {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 16 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err("gateway id must be 16 lowercase hex digits");
        }
        Ok(Self(
            u64::from_str_radix(s, 16)
                .expect("validated 16-digit hex id")
                .to_be_bytes(),
        ))
    }
}
impl TryFrom<String> for GatewayDeviceId {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}
impl fmt::Display for GatewayDeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", u64::from_be_bytes(self.0))
    }
}
impl From<GatewayDeviceId> for String {
    fn from(id: GatewayDeviceId) -> Self {
        id.to_string()
    }
}

pub fn simultaneous_dial_initiator_wins(local_pub: &[u8; 32], remote_pub: &[u8; 32]) -> bool {
    local_pub < remote_pub
}

/// Per-boot feed node. Never substitute the persisted host identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HiveNodeId(pub String);

impl HiveNodeId {
    pub fn for_boot() -> Result<Self, getrandom::Error> {
        let mut bytes = [0; 6];
        getrandom::fill(&mut bytes)?;
        Ok(Self(URL_SAFE_NO_PAD.encode(bytes)))
    }
}

/// Stable identity stored in hive/id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HiveHostId(pub String);

impl HiveHostId {
    /// Called by storage only on first initialization. Match rooms.js shortId byte for byte.
    pub fn mint() -> Result<Self, getrandom::Error> {
        let mut bytes = [0; 5];
        getrandom::fill(&mut bytes)?;
        Ok(Self::from_bytes(bytes))
    }
    fn from_bytes(bytes: [u8; 5]) -> Self {
        Self(
            bytes
                .into_iter()
                .map(|b| char::from_digit(u32::from(b % 36), 36).expect("digit modulo 36"))
                .collect(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnToken(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HaltGeneration(pub u64);

pub fn js_platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        os => os,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fingerprint_is_first_eight_bytes() {
        let id = GatewayDeviceId::from_public_key(&[0; 32]);
        assert_eq!(id.to_string(), "66687aadf862bd77");
        assert_eq!(serde_json::to_string(&id).unwrap(), r#""66687aadf862bd77""#);
        assert_eq!("66687aadf862bd77".parse(), Ok(id));
    }
    #[test]
    fn strict_canonical_json() {
        let id: GatewayDeviceId = serde_json::from_str(r#""00000000000000ab""#).unwrap();
        assert_eq!(id.to_string(), "00000000000000ab");
        for s in [
            "",
            "123456789abcdef",
            "123456789abcdef00",
            "66687AADF862BD77",
            "+000000000000001",
            "g000000000000001",
            "66687aadf862bd7766687aadf862bd77",
        ] {
            assert!(serde_json::from_value::<GatewayDeviceId>(s.into()).is_err());
        }
    }
    #[test]
    fn smaller_public_key_wins_even_when_fingerprint_is_larger() {
        let (a, b) = ([0; 32], [3; 32]);
        assert!(
            GatewayDeviceId::from_public_key(&a).to_string()
                > GatewayDeviceId::from_public_key(&b).to_string()
        );
        assert!(simultaneous_dial_initiator_wins(&a, &b));
        assert!(!simultaneous_dial_initiator_wins(&b, &a));
        assert!(!simultaneous_dial_initiator_wins(&b, &b));
        let mut last = a;
        last[31] = 1;
        assert!(simultaneous_dial_initiator_wins(&a, &last));
    }
    #[test]
    fn strong_ids_keep_scalar_shapes() {
        assert_eq!(
            serde_json::json!([
                HiveNodeId("n".into()),
                HiveHostId("h".into()),
                InstanceId(2),
                TurnToken(3),
                HaltGeneration(4)
            ]),
            serde_json::json!(["n", "h", 2, 3, 4])
        );
    }
    #[test]
    fn boot_and_persistent_id_encodings() {
        let node = HiveNodeId::for_boot().unwrap();
        assert_eq!(node.0.len(), 8);
        assert_eq!(URL_SAFE_NO_PAD.decode(node.0).unwrap().len(), 6);
        assert_eq!(HiveHostId::from_bytes([0, 10, 35, 36, 255]).0, "0az03");
        let host = HiveHostId::mint().unwrap();
        assert_eq!(host.0.len(), 5);
        assert!(
            host.0
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        );
    }
    #[test]
    fn node_platform() {
        #[cfg(windows)]
        assert_eq!(js_platform_name(), "win32");
        #[cfg(target_os = "macos")]
        assert_eq!(js_platform_name(), "darwin");
        #[cfg(target_os = "linux")]
        assert_eq!(js_platform_name(), "linux");
    }
}
