use crate::{Table::*, *};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use curve25519_dalek::montgomery::MontgomeryPoint;
use dsh_types::{GatewayDeviceId, HiveHostId};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

const CONFIGS: [(&str, Table); 7] = [
    ("settings.json", Settings),
    ("session-settings.json", Settings),
    ("channels.json", ChannelRegistry),
    ("model-channels.json", ChannelRegistry),
    ("custom-agents.json", CustomAgents),
    ("custom-acp.json", CustomAgents),
    ("hive/defaults.json", PeerDefaults),
];
fn invalid(path: &Path, msg: &str) -> StorageError {
    StorageError::Invalid(format!("{}: {msg}", path.display()))
}
fn text(path: &Path) -> Result<Option<String>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
    }
    let mut file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StorageError::LegacyIo(path.into(), e)),
    };
    #[cfg(unix)]
    file.try_lock_shared()
        .map_err(|e| StorageError::LegacyIo(path.into(), e.into()))?;
    let mut buf = String::new();
    io::Read::read_to_string(&mut file, &mut buf)
        .map_err(|e| StorageError::LegacyIo(path.into(), e))?;
    Ok(Some(buf))
}
fn parse(path: &Path, s: &str) -> Result<Value> {
    serde_json::from_str(s).map_err(|e| invalid(path, &e.to_string()))
}
fn json_file(path: &Path) -> Result<Option<Value>> {
    text(path)?.map(|s| parse(path, &s)).transpose()
}
fn key(v: &Value, path: &Path) -> Result<[u8; 32]> {
    v.as_str()
        .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| invalid(path, "invalid X25519 key"))
}
fn gateway(root: &Path, m: &mut Mutation) -> Result<()> {
    let path = root.join("gateway/identity.json");
    let identity = json_file(&path)?;
    if let Some(v) = &identity {
        let public = key(&v["publicKey"], &path)?;
        let private = key(&v["privateKey"], &path)?;
        if v["v"] != 1 || MontgomeryPoint::mul_base_clamped(private).to_bytes() != public {
            return Err(invalid(&path, "identity version or key pair mismatch"));
        }
        m.put(Meta, "gateway_identity", v.clone());
        m.put(
            Meta,
            "gateway_device_id",
            json!(GatewayDeviceId::from_public_key(&public)),
        );
    }
    let path = root.join("gateway/devices.json");
    if let Some(v) = json_file(&path)? {
        let mut seen = std::collections::HashSet::new();
        for device in v
            .as_array()
            .ok_or_else(|| invalid(&path, "expected devices array"))?
        {
            let id =
                GatewayDeviceId::from_public_key(&key(&device["publicKey"], &path)?).to_string();
            if identity.is_none() || device["id"] != id || !seen.insert(id.clone()) {
                return Err(invalid(&path, "missing identity or inconsistent device id"));
            }
            m.put(Devices, id, device.clone());
        }
    }
    Ok(())
}
fn state(m: &mut Mutation, path: &Path, v: &Value, room: Option<&str>) -> Result<()> {
    let obj = v
        .as_object()
        .ok_or_else(|| invalid(path, "expected room state object"))?;
    if let Some(r) = room {
        validate_component(r)?;
        let mut metadata = obj.clone();
        metadata.remove("told");
        metadata.remove("bindings");
        m.put(Rooms, r, Value::Object(metadata));
        for (field, t) in [("told", RoomTold), ("bindings", RoomBindings)] {
            if let Some(seats) = obj.get(field) {
                for (seat, val) in seats
                    .as_object()
                    .ok_or_else(|| invalid(path, "invalid seat map"))?
                {
                    if t == RoomTold
                        && !val
                            .as_array()
                            .is_some_and(|ids| ids.iter().all(Value::is_string))
                    {
                        return Err(invalid(path, "invalid told list"));
                    }
                    let mut val = val.clone();
                    if t == RoomBindings {
                        if !val.is_object() {
                            return Err(invalid(path, "invalid binding"));
                        }
                        val["room"] = json!(r);
                        val["seat"] = json!(seat);
                    }
                    m.put(t, format!("{r}/{seat}"), val);
                }
            }
        }
    } else if let Some(rooms) = obj.get("rooms") {
        for (r, s) in rooms
            .as_object()
            .ok_or_else(|| invalid(path, "invalid rooms"))?
        {
            state(m, path, s, Some(r))?;
        }
    }
    Ok(())
}
fn logs(root: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    safe_directory(root)?;
    let mut entries = fs::read_dir(root)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let p = entry.path();
        if entry.file_name() == "files" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            logs(&p, paths)?;
        } else if p.extension().is_some_and(|s| s == "jsonl") || entry.file_name() == "state.json" {
            paths.push(p);
        }
    }
    Ok(())
}
pub(crate) fn load(root: &Path) -> Result<Mutation> {
    let mut m = Mutation::default();
    gateway(root, &mut m)?;
    for (name, t) in CONFIGS {
        let p = root.join(name);
        if let Some(v) = json_file(&p)? {
            let valid = match name {
                "model-channels.json" => v["channels"].is_array(),
                "custom-acp.json" => v.as_array().is_some_and(|entries| {
                    let mut keys = std::collections::HashSet::new();
                    entries.iter().all(|e| {
                        e["key"].as_str().is_some_and(|k| {
                            k.starts_with("custom-") && k.len() > 7 && keys.insert(k)
                        }) && e["label"].as_str().is_some_and(|l| !l.trim().is_empty())
                            && e["command"].as_str().is_some_and(|c| !c.trim().is_empty())
                            && e["args"]
                                .as_array()
                                .is_some_and(|args| args.iter().all(Value::is_string))
                    })
                }),
                _ if t == Settings || t == PeerDefaults => v.is_object(),
                _ => v.is_array() || v.is_object(),
            };
            if !valid {
                return Err(invalid(&p, "invalid configuration"));
            }
            m.put(t, name, v);
        }
    }
    let hive = root.join("hive");
    let rooms = root.join("rooms");
    let mut paths = vec![hive.join("rooms.jsonl"), hive.join("state.json")];
    logs(&rooms, &mut paths)?;
    // Apply room state after all journals, including per-room journals.
    paths.sort_by_key(|p| p.ends_with("state.json"));
    let mut rooms_seen = std::collections::HashSet::new();
    let mut seen = BTreeMap::new();
    let mut index = 0u64;
    for path in paths {
        let Some(s) = text(&path)? else { continue };
        let hint = path
            .strip_prefix(&rooms)
            .ok()
            .and_then(|p| p.parent())
            .and_then(|p| p.iter().next())
            .and_then(|p| p.to_str());
        if path.ends_with("state.json") {
            let v = parse(&path, &s)?;
            state(&mut m, &path, &v, hint)?;
            continue;
        }
        for line in s.lines().filter(|l| !l.trim().is_empty()) {
            let v = parse(&path, line)?;
            let r = v["room"]
                .as_str()
                .or(hint)
                .or_else(|| path.strip_prefix(&rooms).ok()?.file_stem()?.to_str())
                .ok_or_else(|| invalid(&path, "missing room"))?;
            validate_component(r)?;
            if rooms_seen.insert(r.to_owned()) {
                m.put(Rooms, r, json!({}));
            }
            if let Some(seat) = v["seat"]
                .as_str()
                .filter(|_| v.get("record").is_none() && v.get("id").is_none())
            {
                m.put(RoomBindings, format!("{r}/{seat}"), v.clone());
                continue;
            }
            let rec = v.get("record").unwrap_or(&v);
            let id = rec["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid(&path, "missing record id"))?;
            let k = format!("{r}/{id}");
            if let Some(prev) = seen.insert(k.clone(), rec.clone()) {
                if prev != *rec {
                    return Err(invalid(&path, "conflicting record id"));
                }
                continue;
            }
            m.put(RoomRecords, k, rec.clone());
            m.put(RoomOrder, format!("{r}/{index:020}"), json!(id));
            index += 1;
            if let Some(files) = rec.get("files") {
                for f in files
                    .as_array()
                    .ok_or_else(|| invalid(&path, "invalid files"))?
                {
                    let name = attachment_name(f)?;
                    m.put(Attachments, format!("{r}/{name}"), f.clone());
                }
            }
        }
    }
    let talk = hive.join("talk.jsonl");
    if let Some(s) = text(&talk)? {
        let mut count = 0;
        for line in s.lines().filter(|l| !l.trim().is_empty()) {
            m.put(
                FeedEntries,
                format!("talk/{count:020}"),
                parse(&talk, line)?,
            );
            count += 1;
        }
        m.put(FeedMeta, "talk", json!({"count":count}));
    }
    let p = hive.join("id");
    let host = match text(&p)? {
        Some(id)
            if !id.trim().is_empty() && id.trim().bytes().all(|c| c.is_ascii_alphanumeric()) =>
        {
            HiveHostId(id.trim().to_string())
        }
        Some(_) => return Err(invalid(&p, "invalid hive id")),
        None if index > 0 || talk.try_exists()? => {
            return Err(invalid(&p, "missing hive id for existing history"));
        }
        None => HiveHostId::mint().map_err(io::Error::other)?,
    };
    m.put(Meta, "hive_host_id", json!(host));
    m.put(Meta, "migrated_from_v1", json!(true));
    Ok(m)
}

fn output(root: &Path, name: &str, data: &[u8]) -> Result<()> {
    let path = root.join(name);
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)?;
    Ok(())
}
impl CoreStore {
    /// Export into a new directory, never over a running legacy installation.
    pub fn export_legacy_snapshot(&self, destination: &Path) -> Result<()> {
        let root = destination.to_owned();
        self.run(move |w| {
            let host = w.summary()?.host;
            fs::create_dir(&root)?;
            for dir in ["hive", "gateway"] {
                fs::create_dir(root.join(dir))?;
            }
            let save = |name: &str, v: &Value| output(&root, name, &serde_json::to_vec(v)?);
            for (name, t) in CONFIGS {
                if let Some(v) = w.get(t, name)? {
                    save(name, &v)?;
                }
            }
            if let Some(v) = w.get(Meta, "gateway_identity")? {
                save("gateway/identity.json", &v)?;
            }
            save(
                "gateway/devices.json",
                &Value::Array(w.rows(Devices)?.into_iter().map(|(_, v)| v).collect()),
            )?;
            output(&root, "hive/id", host.0.as_bytes())?;
            let mut state = json!({"rooms":{}});
            for (r, v) in w.rows(Rooms)? {
                state["rooms"][r] = v;
            }
            let mut lines = Vec::new();
            let mut line = |v: Value| -> Result<()> {
                serde_json::to_writer(&mut lines, &v)?;
                lines.push(b'\n');
                Ok(())
            };
            for (k, id) in w.rows(RoomOrder)? {
                let (r, _) = split(&k)?;
                let record = w
                    .get(
                        RoomRecords,
                        &format!(
                            "{r}/{}",
                            id.as_str().ok_or_else(|| invalid(&root, "invalid order"))?
                        ),
                    )?
                    .ok_or_else(|| invalid(&root, "missing record"))?;
                line(json!({"room":r,"record":record}))?;
            }
            for (k, v) in w.rows(RoomBindings)? {
                let (r, s) = split(&k)?;
                let mut row = v;
                if !row.is_object() {
                    return Err(invalid(&root, "invalid binding"));
                }
                row["seat"] = json!(s);
                row["room"] = json!(r);
                line(row)?;
            }
            for (k, v) in w.rows(RoomTold)? {
                let (r, s) = split(&k)?;
                state["rooms"][r]["told"][s] = v;
            }
            save("hive/state.json", &state)?;
            output(&root, "hive/rooms.jsonl", &lines)?;
            lines.clear();
            for (k, v) in w.rows(FeedEntries)? {
                if k.starts_with("talk/") {
                    serde_json::to_writer(&mut lines, &v)?;
                    lines.push(b'\n');
                }
            }
            output(&root, "hive/talk.jsonl", &lines)?;
            for (k, f) in w.rows(Attachments)? {
                if f["host"] != host.0 {
                    continue;
                }
                let (r, _) = split(&k)?;
                let name = attachment_name(&f)?;
                let dir = files_dir(&w.root, r)?;
                let target = root.join("rooms").join(r).join("files");
                fs::create_dir_all(&target)?;
                let src = dir.join(&name);
                if !fs::symlink_metadata(&src)?.is_file() {
                    return Err(invalid(&src, "not a regular file"));
                }
                fs::copy(src, target.join(name))?;
            }
            Ok(())
        })
    }
}
