use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use dsh_storage::{Table::*, *};
use serde_json::json;
use std::{fs, io::Write, sync::Arc};
use tempfile::tempdir;

#[test]
fn rollback_no_publication_and_restart() {
    let dir = tempdir().unwrap();
    let s = CoreStore::open_dir(dir.path()).unwrap();
    let mut m = Mutation::default();
    m.put(Settings, "a", json!(1));
    m.events.push(json!({"seq":MAX_SAFE_INTEGER}));
    m.effects.push(json!("broadcast"));
    let mut bad = m.clone();
    bad.put(Outbox, "b", json!({"seq": MAX_SAFE_INTEGER+1}));
    assert!(s.commit(bad).is_err());
    assert_eq!(s.get(Settings, "a").unwrap(), None);
    let c = s.commit(m.clone()).unwrap();
    assert_eq!(c.events, m.events);
    assert_eq!(c.effects, m.effects);
    assert!(matches!(
        CoreStore::inspect(dir.path()),
        RecoveryState::Unavailable(_)
    ));
    drop(s);
    let s = CoreStore::open_dir(dir.path()).unwrap();
    assert_eq!(s.get(Settings, "a").unwrap(), Some(json!(1)));
}
#[test]
fn legacy_round_trip_and_gc() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    for p in ["gateway", "hive", "rooms/a/files", "rooms/b/files"] {
        fs::create_dir_all(r.join(p)).unwrap();
    }
    let secret = [7; 32];
    let public = curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(secret).to_bytes();
    let identity = json!({"v":1,"privateKey":B64.encode(secret),"publicKey":B64.encode(public),"name":"主机","port":9876});
    let devices: Vec<_> = ["app", "computer"]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| {
            let key = [i as u8 + 1; 32];
            json!({
                "id":dsh_types::GatewayDeviceId::from_public_key(&key),"name":"设备",
                "kind":kind,"publicKey":B64.encode(key),"lastSeen":123,"pairedAt":12
            })
        })
        .collect();
    for (name, v) in [
        ("gateway/identity.json", identity.clone()),
        ("settings.json", json!({"theme":"dark"})),
        ("channels.json", json!([{"id":"legacy"}])),
        ("custom-agents.json", json!([{"id":"custom"}])),
        ("gateway/devices.json", json!(devices)),
        ("session-settings.json", json!({"maxLive":4})),
        (
            "custom-acp.json",
            json!([{ "key":"custom-1","command":"a","args":[],"label":"a"}]),
        ),
        ("model-channels.json", json!({"channels":[{"id":"x"}]})),
        ("hive/defaults.json", json!({"a":{"effort":"x"}})),
        (
            "hive/state.json",
            json!({"rooms":{"a":{"told":{"s":["1"]}}}}),
        ),
    ] {
        fs::write(r.join(name), v.to_string()).unwrap();
    }
    fs::write(r.join("hive/id"), "abc12\n").unwrap();
    fs::write(r.join("hive/talk.jsonl"), "{\"say\":\"hi\"}\n").unwrap();
    let mut log = fs::File::create(r.join("hive/rooms.jsonl")).unwrap();
    for row in [
        json!({"room":"a","record":{"id":"1","time":1,"files":[{"host":"abc12","id":"f","name":"doc"}]}}),
        json!({"room":"a","record":{"id":"2","task":"t","on":"1","change":{"made":[{"path":r.join("made")} ]}}}),
        json!({"room":"a","record":{"id":"3","task":"t","on":"1"}}),
        json!({"room":"a","seat":"s","handle":"x","cwd":"C:/"}),
    ] {
        writeln!(log, "{row}").unwrap();
    }
    drop(log);
    fs::write(r.join("rooms/b/history.jsonl"), "{\"id\":\"4\"}\n").unwrap();
    fs::write(
        r.join("rooms/b/state.json"),
        r#"{"bindings":{"seat":{"handle":"h"}},"told":{"seat":["4"]},"title":"test"}"#,
    )
    .unwrap();
    for p in ["rooms/a/files/f-doc", "rooms/b/files/keep", "made"] {
        fs::write(r.join(p), b"ok").unwrap();
    }
    let s = CoreStore::open_dir(r).unwrap();
    assert_eq!(
        s.get(Meta, "gateway_device_id").unwrap(),
        Some(json!(dsh_types::GatewayDeviceId::from_public_key(&public)))
    );
    assert_eq!(s.get(Meta, "migrated_from_v1").unwrap(), Some(json!(true)));
    assert_eq!(s.get(Meta, "gateway_identity").unwrap(), Some(identity));
    assert_eq!(s.get(Meta, "hive_host_id").unwrap(), Some(json!("abc12")));
    for d in devices {
        assert_eq!(s.get(Devices, d["id"].as_str().unwrap()).unwrap(), Some(d));
    }
    for (t, n) in [
        (Rooms, 2),
        (RoomRecords, 4),
        (RoomOrder, 4),
        (RoomBindings, 2),
        (RoomTold, 2),
        (Attachments, 1),
        (Settings, 2),
        (FeedEntries, 1),
        (CustomAgents, 2),
        (ChannelRegistry, 2),
        (PeerDefaults, 1),
    ] {
        assert_eq!(s.rows(t).unwrap().len(), n, "{t:?}");
    }
    let dest = r.join("snapshot");
    s.export_legacy_snapshot(&dest).unwrap();
    assert!(s.export_legacy_snapshot(&dest).is_err());
    let restored = CoreStore::open_dir(&dest).unwrap();
    for t in [
        Devices,
        Meta,
        Rooms,
        RoomRecords,
        RoomBindings,
        RoomTold,
        Settings,
        FeedEntries,
        CustomAgents,
        ChannelRegistry,
        PeerDefaults,
    ] {
        assert_eq!(s.rows(t).unwrap(), restored.rows(t).unwrap());
    }
    s.expire_rooms(&["a"]).unwrap();
    assert!(!r.join("rooms/a/files/f-doc").exists());
    assert!(r.join("made").exists());
    assert!(r.join("rooms/b/files/keep").exists());
    assert!(r.join("hive/rooms.jsonl").exists());
    drop(s);
    assert_eq!(
        CoreStore::open_dir(r).unwrap().rows(Rooms).unwrap().len(),
        1
    );
}
#[test]
fn failed_restore_never_collects_or_marks_migration() {
    let dir = tempdir().unwrap();
    let r = dir.path();
    fs::create_dir_all(r.join("rooms/r/files")).unwrap();
    fs::create_dir(r.join("hive")).unwrap();
    fs::write(r.join("hive/id"), "abc12").unwrap();
    let f = r.join("rooms/r/files/kept");
    fs::write(&f, "ok").unwrap();
    fs::write(r.join("hive/rooms.jsonl"), "{bad").unwrap();
    assert!(matches!(CoreStore::inspect(r), RecoveryState::Corrupted(_)));
    assert!(f.exists());
    fs::write(
        r.join("hive/rooms.jsonl"),
        "{\"room\":\"r\",\"record\":{\"id\":\"a\"}}",
    )
    .unwrap();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(r.join("hive/rooms.jsonl"))
            .unwrap();
        assert!(matches!(
            CoreStore::inspect(r),
            RecoveryState::Unavailable(_)
        ));
        assert!(f.exists());
    }
    let s = CoreStore::open_dir(r).unwrap();
    assert_eq!(s.rows(Rooms).unwrap().len(), 1);
    assert!(f.exists());
}
#[test]
fn concurrent_no_clobber() {
    let dir = Arc::new(tempdir().unwrap());
    let ts: Vec<_> = (0..8)
        .map(|i| {
            let d = dir.clone();
            std::thread::spawn(move || {
                let mut u = FileUploads::new(d.path());
                let id = u
                    .put("../report.pdf", "QQ==", None, true)
                    .unwrap()
                    .upload
                    .unwrap();
                let p = u
                    .put("x", &B64.encode([i]), Some(&id), false)
                    .unwrap()
                    .path
                    .unwrap();
                assert!(u.put("x", "QQ==", Some(&id), false).is_err());
                assert_eq!(fs::read(&p).unwrap(), [65, i]);
                p
            })
        })
        .collect();
    let paths: std::collections::HashSet<_> = ts.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(paths.len(), 8);
    assert!(paths.iter().any(|p| p.ends_with("report-8.pdf")));
}
#[test]
fn quotas_and_frame() {
    use base64::engine::general_purpose::STANDARD;
    let d = tempdir().unwrap();
    let mut u = FileUploads::new(d.path());
    let reply = u
        .put_frame(br#"{"op":"put-file","name":"hello","data":"YQ=="}"#)
        .unwrap();
    assert_eq!(fs::read(reply.path.unwrap()).unwrap(), b"a");
    assert!(u.put_frame(&vec![b' '; WS_LIMIT + 1]).is_err());
    assert!(decode_attachments(&["YQ=="; 7]).is_err());
    assert_eq!(decode_attachments(&["YQ=="; 6]).unwrap().len(), 6);
    let a = STANDARD.encode(vec![0; MAX_FILE_BYTES]);
    let b = STANDARD.encode(vec![0; MAX_MESSAGE_BYTES - MAX_FILE_BYTES]);
    assert!(decode_attachments(&[&a, &b]).is_ok());
    assert!(decode_attachments(&[&a, &b, "YQ=="]).is_err());
    assert!(decode_attachments(&[&STANDARD.encode(vec![0; MAX_FILE_BYTES + 1])]).is_err());
    let mut images = RegisteredImages::default();
    let f = d.path().join("image");
    let file = fs::File::create(&f).unwrap();
    images.register("id".into(), f);
    assert!(images.read("other").is_err());
    file.set_len(MAX_IMAGE_BYTES as u64).unwrap();
    assert_eq!(images.read("id").unwrap().len(), MAX_IMAGE_BYTES);
    file.set_len(MAX_IMAGE_BYTES as u64 + 1).unwrap();
    assert!(images.read("id").is_err());
}
#[cfg(windows)]
#[test]
fn locked_part_does_not_block_sibling_cleanup() {
    use std::{os::windows::fs::OpenOptionsExt, time::Duration};
    let d = tempdir().unwrap();
    let mut u = FileUploads::new(d.path());
    let a = u
        .put("bad*.pdf", "YQ==", None, true)
        .unwrap()
        .upload
        .unwrap();
    let b = u.put("b", "YQ==", None, true).unwrap().upload.unwrap();
    let path = |id: &str| d.path().join(format!(".dsh-go/uploads/.{id}.part"));
    assert!(u.put("a", "Yg==", Some(&a), false).is_err());
    assert_eq!(u.state(&a), Some(UploadState::Sealed));
    assert!(u.put("a", "Yg==", Some(&a), false).is_err());
    assert_eq!(fs::read(path(&a)).unwrap(), b"ab");
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path(&a))
        .unwrap();
    let failures = u.cleanup(Duration::ZERO);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, a);
    assert!(!path(&b).exists());
    drop(lock);
    assert!(u.cleanup(Duration::ZERO).is_empty());
    assert!(!path(&a).exists());
}
#[cfg(windows)]
#[test]
fn pending_unlinks_survive_restart() {
    use std::os::windows::fs::OpenOptionsExt;
    let d = tempdir().unwrap();
    let dir = d.path().join("rooms/x/files");
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join("f-x");
    fs::write(&p, "data").unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&p)
        .unwrap();
    let store = CoreStore::open_dir(d.path()).unwrap();
    let mut m = Mutation::default();
    m.put(Rooms, "x", json!({}));
    let _ = store.commit(m).unwrap();
    assert!(store.expire_rooms(&["x"]).is_err());
    assert!(p.exists());
    assert!(store.rows(Rooms).unwrap().is_empty());
    assert_eq!(store.rows(PendingFileDeletes).unwrap().len(), 1);
    drop(store);
    drop(lock);
    let store = CoreStore::open_dir(d.path()).unwrap();
    assert_eq!(store.retry_pending_deletes().unwrap(), 1);
    assert!(!p.exists());
    assert!(store.rows(PendingFileDeletes).unwrap().is_empty());
}
#[test]
fn corrupt_identity_and_truncated_database() {
    let d = tempdir().unwrap();
    let p = d.path().join("gateway");
    fs::create_dir(&p).unwrap();
    let f = p.join("identity.json");
    let bad =
        json!({"v":1,"privateKey":B64.encode([1;32]),"publicKey":B64.encode([1;32])}).to_string();
    fs::write(&f, &bad).unwrap();
    assert!(matches!(
        CoreStore::inspect(d.path()),
        RecoveryState::Corrupted(_)
    ));
    assert_eq!(fs::read_to_string(f).unwrap(), bad);
    let d = tempdir().unwrap();
    fs::write(d.path().join("core.redb"), []).unwrap();
    assert!(matches!(
        CoreStore::inspect(d.path()),
        RecoveryState::Corrupted(_)
    ));
}
#[test]
fn malformed_restore_blocks_expiry() {
    let d = tempdir().unwrap();
    let dir = d.path().join("rooms/active/files");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("keep");
    fs::write(&file, "ok").unwrap();
    let store = CoreStore::open_dir(d.path()).unwrap();
    let mut m = Mutation::default();
    m.put(Rooms, "active", json!({}));
    m.put(RoomRecords, "lost/r", json!({"id":"r"}));
    let _ = store.commit(m).unwrap();
    assert!(matches!(store.recover(), RecoveryState::Corrupted(_)));
    assert!(store.expire_rooms(&["active"]).is_err());
    assert!(file.exists());
    assert!(store.rows(PendingFileDeletes).unwrap().is_empty());
    assert!(store.get(Rooms, "active").unwrap().is_some());
}
