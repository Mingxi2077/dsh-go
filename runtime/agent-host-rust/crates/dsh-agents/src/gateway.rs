//! Pairing and presence for an external Noise listener. Only the listener can
//! supply a Transport; HTTP requests cannot assert a peer identity.
use crate::{
    ChannelError, Reply, bad, err, failed,
    files::save,
    now, s,
    server::{Gateway, PeerContext},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dsh_protocol::noise::Transport;
use dsh_types::GatewayDeviceId;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::sync::watch;
struct Registry {
    devices: Value,
    pair: Option<(String, u64)>,
    file: PathBuf,
    key: String,
    addresses: Vec<String>,
    port: u16,
    watch: watch::Sender<Value>,
}
impl Registry {
    fn commit(&mut self, devices: Value) -> Result<(), ChannelError> {
        save(&self.file, &serde_json::to_vec(&devices).map_err(failed)?)?;
        self.devices = devices;
        Ok(())
    }
    fn publish(&self) -> Value {
        let pairing=self.pair.as_ref().filter(|(_,expires)|*expires>now()).map(|(secret,expires)|{
 let mut link=reqwest::Url::parse("dshgo://pair").expect("literal pairing URI");link.query_pairs_mut().append_pair("v","1").append_pair("k",&self.key).append_pair("s",secret).append_pair("n",s(&self.devices,"name"));json!({"link":format!("{}&a={}",link.as_str().replace('+',"%20"),self.addresses.join(",")),"expires":expires})});
        let records = self.devices["devices"]
            .as_object()
            .expect("validated device registry")
            .values()
            .map(|entry| {
                let mut row = entry.clone();
                row.as_object_mut()
                    .expect("device record")
                    .remove("publicKey");
                row
            })
            .collect::<Vec<_>>();
        let view = json!({"v":1,"id":self.devices["id"],"name":self.devices["name"],"listening":self.port!=0,"port":self.port,"addresses":self.addresses,"firewall":"unknown","pairing":pairing,"devices":records});
        self.watch.send_replace(view.clone());
        view
    }
}
#[derive(Clone)]
pub struct GatewayRegistry(Arc<Mutex<Registry>>);
impl GatewayRegistry {
    pub fn new(
        root: &Path,
        public_key: [u8; 32],
        name: &str,
        port: u16,
        addresses: Vec<String>,
    ) -> std::io::Result<Self> {
        let file = root.join("paired-devices.json");
        let id = GatewayDeviceId::from_public_key(&public_key);
        let mut devices = if file.exists() {
            serde_json::from_slice(&std::fs::read(&file)?)?
        } else {
            json!({"id":id,"name":name,"devices":{}})
        };
        if devices["id"] != json!(id) {
            return Err(std::io::Error::other("gateway identity mismatch"));
        }
        for device in devices["devices"]
            .as_object_mut()
            .ok_or_else(|| std::io::Error::other("invalid device registry"))?
            .values_mut()
        {
            device["online"] = false.into();
            device["path"] = Value::Null;
        }
        let state = Registry {
            file,
            devices,
            key: URL_SAFE_NO_PAD.encode(public_key),
            port,
            addresses,
            pair: None,
            watch: watch::channel(Value::Null).0,
        };
        state.publish();
        Ok(Self(Arc::new(Mutex::new(state))))
    }
    pub fn accept(
        &self,
        transport: &impl Transport,
        hello: &Value,
    ) -> Result<PeerContext, ChannelError> {
        if hello["v"] != 1 {
            return Err(err("version", "expected v1"));
        }
        let context = PeerContext::from_transport(transport);
        let key = URL_SAFE_NO_PAD.encode(transport.remote_public_key());
        let id = context.device.to_string();
        let mut state = self.0.lock().expect("gateway lock poisoned");
        let mut data = state.devices.clone();
        let row = &mut data["devices"][&id];
        let pairing = row.is_null();
        if pairing {
            if !state.pair.as_ref().is_some_and(|(secret, expires)| {
                *expires > now() && bool::from(secret.as_bytes().ct_eq(s(hello, "pair").as_bytes()))
            }) {
                return Err(err("unauthorized", "unknown device"));
            }
            *row = json!({"id":id,"publicKey":key,"kind":if hello["kind"]=="computer"{"computer"}else{"app"},"name":s(hello,"name").chars().take(64).collect::<String>(),"platform":s(hello,"platform").chars().take(32).collect::<String>()});
        } else if row["publicKey"] != key {
            return Err(err("unauthorized", "device key mismatch"));
        }
        row["online"] = true.into();
        row["lastSeen"] = now().into();
        row["path"] = "lan".into();
        state.commit(data)?;
        if pairing {
            state.pair = None
        }
        state.publish();
        Ok(context)
    }
    pub fn disconnected(&self, peer: PeerContext) {
        let mut state = self.0.lock().expect("gateway lock poisoned");
        if let Some(row) = state.devices["devices"].get_mut(peer.device.to_string()) {
            row["online"] = false.into();
            row["path"] = Value::Null;
            row["lastSeen"] = now().into();
            state.publish();
        }
    }
}
#[async_trait::async_trait]
impl Gateway for GatewayRegistry {
    fn states(&self) -> watch::Receiver<Value> {
        self.0
            .lock()
            .expect("gateway lock poisoned")
            .watch
            .subscribe()
    }
    async fn command(&self, m: Value) -> Reply {
        let mut state = self.0.lock().expect("gateway lock poisoned");
        match s(&m, "action") {
            "pair" => {
                if state.port == 0 {
                    return Err(failed("gateway has no listener"));
                }
                if state
                    .pair
                    .as_ref()
                    .is_none_or(|(_, expires)| *expires <= now() + 60_000)
                {
                    let mut bytes = [0; 16];
                    getrandom::fill(&mut bytes).map_err(failed)?;
                    let expires = now() + 300_000;
                    state.pair = Some((URL_SAFE_NO_PAD.encode(bytes), expires));
                    let weak = Arc::downgrade(&self.0);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(300)).await;
                        if let Some(state) = weak.upgrade() {
                            let mut state = state.lock().expect("state lock poisoned");
                            if state.pair.as_ref().is_some_and(|(_, e)| *e == expires) {
                                state.pair = None;
                                state.publish();
                            }
                        }
                    });
                }
            }
            "cancel" => state.pair = None,
            "rename" => {
                let name = s(&m, "name").trim();
                if name.is_empty() || name.encode_utf16().count() > 64 {
                    return Err(bad("invalid device name"));
                }
                let mut next = state.devices.clone();
                next["name"] = name.into();
                state.commit(next)?
            }
            "remove" => {
                let mut next = state.devices.clone();
                if next["devices"]
                    .as_object_mut()
                    .expect("validated device registry")
                    .remove(s(&m, "id"))
                    .is_none()
                {
                    return Err(err("not-found", "no such device"));
                }
                state.commit(next)?
            }
            "join" | "firewall" => {
                return Err(err("unsupported", "operation requires the native gateway"));
            }
            _ => {
                return Err(bad(
                    "action must be pair, cancel, join, rename, remove or firewall",
                ));
            }
        }
        Ok(state.publish())
    }
}
