use crate::{
    identity::{Identity, key},
    invalid,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use sha2::{Digest, Sha256};
use std::{fmt::Write, io};
use subtle::ConstantTimeEq;

pub struct Link {
    pub public_key: [u8; 32],
    pub secret: String,
    pub name: String,
    pub addresses: Vec<String>,
}
impl Link {
    pub fn parse(text: &str) -> io::Result<Self> {
        let url = url::Url::parse(text).map_err(|_| invalid("bad-link"))?;
        let get = |key: &str| {
            url.query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        let secret = get("s");
        let addresses: Vec<_> = get("a")
            .split(',')
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .collect();
        if url.scheme() != "dshgo"
            || url.host_str() != Some("pair")
            || get("v") != "1"
            || secret.is_empty()
            || addresses.is_empty()
        {
            return Err(invalid("bad-link"));
        }
        Ok(Self {
            public_key: key::decode(&get("k")).map_err(|_| invalid("bad-link"))?,
            secret,
            name: get("n"),
            addresses,
        })
    }
}
pub struct Ticket {
    secret: String,
    pub expires: u64,
}
impl Ticket {
    pub fn issue(slot: &mut Option<Self>, now: u64) -> io::Result<&Self> {
        if slot.as_ref().is_none_or(|t| t.expires <= now + 60_000) {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(io::Error::other)?;
            *slot = Some(Self {
                secret: B64.encode(bytes),
                expires: now + 300_000,
            });
        }
        Ok(slot.as_ref().expect("issued pairing slot"))
    }
    pub fn uri(&self, id: &Identity, addresses: &[String]) -> String {
        let mut name = String::new();
        for b in id.name.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                name.push(b as char)
            } else {
                write!(name, "%{b:02X}").expect("writing to String cannot fail");
            }
        }
        format!(
            "dshgo://pair?v=1&k={}&s={}&n={name}&a={}",
            B64.encode(id.public_key),
            self.secret,
            addresses.join(",")
        )
    }
    pub fn consume(slot: &mut Option<Self>, given: &str, now: u64) -> bool {
        if slot.as_ref().is_some_and(|t| {
            t.expires > now && bool::from(Sha256::digest(given).ct_eq(&Sha256::digest(&t.secret)))
        }) {
            *slot = None;
            true
        } else {
            false
        }
    }
}
