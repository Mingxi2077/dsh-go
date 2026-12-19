use crate::invalid;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use dsh_types::GatewayDeviceId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{fs, io, path::Path};

pub(crate) mod key {
    use super::*;
    pub fn serialize<S: serde::Serializer>(key: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&B64.encode(key))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        decode(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
    pub fn decode(s: &str) -> io::Result<[u8; 32]> {
        B64.decode(s)
            .map_err(io::Error::other)?
            .try_into()
            .map_err(|_| invalid("expected 32 bytes"))
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    #[serde(with = "key")]
    pub(crate) private_key: [u8; 32],
    #[serde(with = "key")]
    pub public_key: [u8; 32],
    pub name: String,
    pub port: u16,
    #[serde(flatten)]
    extra: Map<String, Value>,
}
pub fn public_key_of(private: [u8; 32]) -> [u8; 32] {
    curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(private).to_bytes()
}
pub(crate) fn save(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing identity directory"))?,
    )?;
    serde_json::to_writer_pretty(&mut temp, value)?;
    temp.persist(path)?;
    Ok(())
}
impl Identity {
    pub fn generate(name: String) -> io::Result<Self> {
        let mut private_key = [0; 32];
        getrandom::fill(&mut private_key).map_err(io::Error::other)?;
        Ok(Self {
            private_key,
            public_key: public_key_of(private_key),
            name,
            port: 0,
            extra: Map::from_iter([("v".into(), Value::from(1))]),
        })
    }
    pub fn id(&self) -> GatewayDeviceId {
        GatewayDeviceId::from_public_key(&self.public_key)
    }
    pub fn load_or_create(dir: &Path, name: String) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("identity.json");
        match fs::read(&path) {
            Ok(data) => {
                let id: Self = serde_json::from_slice(&data)?;
                if public_key_of(id.private_key) != id.public_key {
                    return Err(invalid("identity key mismatch"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
                }
                Ok(id)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let id = Self::generate(name)?;
                id.save(dir)?;
                Ok(id)
            }
            Err(e) => Err(e),
        }
    }
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        save(&dir.join("identity.json"), self)
    }
}
