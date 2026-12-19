use crate::{ChannelError, bad, err, files::save};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

type Entries = BTreeMap<String, String>;
pub struct CliPaths {
    file: PathBuf,
    entries: Option<Entries>,
}
fn control(v: &str) -> bool {
    v.chars().any(|c| c.is_ascii_control())
}
fn normalize(raw: &Value) -> Result<Option<String>, ChannelError> {
    if raw.is_null() {
        return Ok(None);
    }
    let path = raw
        .as_str()
        .ok_or_else(|| bad("path must be a string or null"))?;
    if control(path) {
        return Err(bad("path must not contain control characters"));
    }
    let mut path = path.trim();
    if path.len() >= 2
        && path.starts_with(['\'', '"'])
        && path.as_bytes().first() == path.as_bytes().last()
    {
        path = path[1..path.len() - 1].trim()
    }
    if path.encode_utf16().count() > 4096 {
        return Err(bad("path must be at most 4096 characters"));
    }
    Ok((!path.is_empty()).then(|| path.to_owned()))
}
impl CliPaths {
    pub fn new(root: &Path) -> Self {
        Self {
            file: root.join("cli-paths.json"),
            entries: None,
        }
    }
    pub fn entries(&mut self) -> Result<&Entries, ChannelError> {
        if self.entries.is_none() {
            let invalid = || {
                err(
                    "cli-paths-invalid",
                    "custom CLI path settings could not be read",
                )
            };
            let mut entries = Entries::new();
            if self.file.try_exists().map_err(|_| invalid())? {
                let data = std::fs::read(&self.file).map_err(|_| invalid())?;
                let map: BTreeMap<String, Value> =
                    serde_json::from_slice(&data).map_err(|_| invalid())?;
                for (id, v) in map {
                    if id.is_empty() || id.encode_utf16().count() > 128 || control(&id) {
                        return Err(invalid());
                    }
                    if let Some(path) = normalize(&v).map_err(|_| invalid())? {
                        entries.insert(id, path);
                    }
                }
            }
            self.entries = Some(entries);
        }
        self.entries
            .as_ref()
            .ok_or_else(|| err("cli-paths-invalid", "custom CLI paths are unavailable"))
    }
    pub fn set(&mut self, id: &str, raw: &Value) -> Result<Option<String>, ChannelError> {
        if control(id) {
            return Err(bad("invalid backend id"));
        }
        let path = normalize(raw)?;
        let mut entries = self.entries()?.clone();
        if let Some(value) = &path {
            entries.insert(id.into(), value.clone());
        } else {
            entries.remove(id);
        }
        save(
            &self.file,
            &serde_json::to_vec(&entries).map_err(crate::failed)?,
        )?;
        self.entries = Some(entries);
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_path_persists_and_null_clears() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut paths = CliPaths::new(root.path());
        let selected = r"C:\Tools\codex.exe";
        assert_eq!(
            paths.set("codex", &Value::String(selected.into()))?,
            Some(selected.into())
        );
        let mut restored = CliPaths::new(root.path());
        assert_eq!(
            restored.entries()?.get("codex").map(String::as_str),
            Some(selected)
        );
        assert_eq!(restored.set("codex", &Value::Null)?, None);
        let mut cleared = CliPaths::new(root.path());
        assert!(!cleared.entries()?.contains_key("codex"));
        Ok(())
    }
}
