#![cfg(windows)]
use dsh_os::*;
use std::{
    env, fs,
    path::Path,
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};
use tempfile::tempdir;
use windows::Win32::{Foundation::*, System::Threading::*};
fn until(timeout: Duration, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < timeout);
        sleep(Duration::from_millis(2));
    }
}
#[test]
fn lock_holder() {
    if let Some(path) = env::var_os("DSH_LOCK_FIXTURE") {
        let _guard = InstanceGuard::acquire(Path::new(&path)).unwrap();
        fs::write(Path::new(&path).join("ready"), "").unwrap();
        sleep(Duration::from_secs(10));
    }
}
#[test]
fn kernel_lock_and_publication() {
    let d = tempdir().unwrap();
    let root = d.path();
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", "lock_holder"])
        .env("DSH_LOCK_FIXTURE", root)
        .spawn()
        .unwrap();
    until(Duration::from_secs(5), || root.join("ready").exists());
    let now = Instant::now();
    let denied = InstanceGuard::acquire(root);
    let elapsed = now.elapsed();
    child.kill().unwrap();
    child.wait().unwrap();
    let now = Instant::now();
    let guard = InstanceGuard::acquire(root).unwrap();
    println!("lock: conflict {elapsed:?}, reacquire {:?}", now.elapsed());
    assert!(matches!(denied, Err(InstanceError::AlreadyRunning)));
    assert!(elapsed < Duration::from_millis(100));
    for pid in [1, 2] {
        guard
            .publish(&dsh_types::HostJsonV1 {
                v: 1,
                url: "localhost".into(),
                token: "fixture".into(),
                pid,
                version: "1".into(),
                build: "test".into(),
                program: None,
                executable: None,
            })
            .unwrap();
    }
    assert_user_only(&root.join("host.json"));
    drop(guard);
    assert!(root.join("host.lock").exists());
    assert_eq!(
        serde_json::from_slice::<dsh_types::HostJsonV1>(&fs::read(root.join("host.json")).unwrap())
            .unwrap()
            .pid,
        2
    );
}
fn exited(pid: u32) -> bool {
    unsafe {
        match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            Ok(p) => {
                let done = WaitForSingleObject(p, 0) == WAIT_OBJECT_0;
                CloseHandle(p).unwrap();
                done
            }
            Err(e) => {
                assert_eq!(e.code(), ERROR_INVALID_PARAMETER.to_hresult());
                true
            }
        }
    }
}
#[test]
fn job_tree() {
    for (suspended, terminate) in [(false, false), (false, true), (true, false)] {
        let dir = tempdir().unwrap();
        let root = dir.path().join("命令 行");
        fs::create_dir(&root).unwrap();
        let cmd = root.join("代理 工具.cmd");
        fs::write(&cmd, "@echo off\r\npython child.py %*\r\n").unwrap();
        fs::write(
            root.join("child.py"),
            r#"import os,subprocess,sys,time
assert sys.argv[1]=='参数 文件'
p=subprocess.Popen(['node','-e','setInterval(()=>{},1000)'])
with open('pids','w') as f: f.write(f'{os.getpid()} {p.pid}')
time.sleep(15)"#,
        )
        .unwrap();
        let broker = JobBroker;
        let broker: &dyn ProcessBroker = &broker;
        let mut child = if suspended {
            let mut c = Command::new("cmd.exe");
            c.current_dir(&root)
                .args(["/d", "/c", "call", "代理 工具.cmd", "参数 文件"]);
            let ExternalProcess::Owned(child) = broker.spawn_owned(&mut c).unwrap() else {
                panic!()
            };
            child
        } else {
            broker
                .spawn_program(&cmd, &[std::ffi::OsStr::new("参数 文件")], Some(&root))
                .unwrap()
        };
        let binding = child.binding;
        assert_eq!(
            binding,
            if suspended {
                JobBinding::Suspended
            } else {
                JobBinding::AtCreation
            }
        );
        let path = root.join("pids");
        until(Duration::from_secs(6), || {
            fs::read_to_string(&path).is_ok_and(|s| s.split_whitespace().count() == 2)
        });
        let mut ids = vec![child.id()];
        ids.extend(
            fs::read_to_string(path)
                .unwrap()
                .split_whitespace()
                .map(|s| s.parse::<u32>().unwrap()),
        );
        assert!(ids.iter().all(|&pid| !exited(pid)));
        let active = child.active_processes().unwrap();
        assert!(active >= 3);
        let all = child.process_ids().unwrap();
        assert_eq!(all.len() as u32, active);
        assert!(ids.iter().all(|pid| all.contains(pid)));
        ids = all;
        let t = Instant::now();
        if terminate {
            child.terminate().unwrap();
            until(Duration::from_millis(500), || {
                child.active_processes().unwrap() == 0
            });
        }
        drop(child);
        until(Duration::from_millis(500), || {
            ids.iter().all(|&pid| exited(pid))
        });
        println!(
            "job: {binding:?}, terminate={terminate}, pids={ids:?}, {active} -> 0 in {:?}",
            t.elapsed()
        );
        assert!(t.elapsed() < Duration::from_millis(500));
    }
}
#[test]
fn dpapi_round_trip() {
    let d = tempdir().unwrap();
    let v = CredentialVault::new(d.path());
    let t = Instant::now();
    v.store("test", b"fake-secret").unwrap();
    assert_eq!(&**v.load("test").unwrap().unwrap(), b"fake-secret");
    println!("DPAPI persist and load: {:?}", t.elapsed());
    let file = fs::read_dir(d.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut data = fs::read(&file).unwrap();
    assert!(!data.windows(11).any(|b| b == b"fake-secret"));
    data[0] ^= 1;
    fs::write(file, data).unwrap();
    assert!(v.load("test").is_err());
    v.remove("test").unwrap();
    assert!(v.load("test").unwrap().is_none());
}
fn assert_user_only(path: &Path) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Security::{Authorization::*, *};
    let f = fs::File::open(path).unwrap();
    unsafe {
        let mut acl = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            HANDLE(f.as_raw_handle()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut acl),
            None,
            Some(&mut descriptor),
        )
        .ok()
        .unwrap();
        let mut control = 0;
        GetSecurityDescriptorControl(descriptor, &mut control, &mut 0).unwrap();
        assert_ne!(control & SE_DACL_PROTECTED.0, 0);
        assert!(!acl.is_null());
        assert_eq!((*acl).AceCount, 1);
        let mut ace = std::ptr::null_mut();
        GetAce(acl, 0, &mut ace).unwrap();
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
        assert_eq!((*ace).Header.AceType, 0);
        let sid = PSID((&raw mut (*ace).SidStart).cast());
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
        let mut buf = [0usize; 128];
        let mut len = 0;
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut len,
        )
        .unwrap();
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        EqualSid(user.User.Sid, sid).unwrap();
        CloseHandle(token).unwrap();
        LocalFree(Some(HLOCAL(descriptor.0)));
    }
}
#[test]
fn suspended_command_and_leases() {
    use std::io::Read;
    use std::process::Stdio;
    let broker = JobBroker;
    let mut c = Command::new("cmd.exe");
    c.args(["/d", "/c", "echo %DSH_TEST% "])
        .env("DSH_TEST", "test")
        .stdout(Stdio::piped());
    let ExternalProcess::Owned(mut child) = broker.spawn_owned(&mut c).unwrap() else {
        panic!()
    };
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(out.trim(), "test");
    let pool = CodexPool::default();
    let lease = pool
        .lease("x", || {
            broker.spawn_owned(Command::new("node").args(["-e", "setInterval(()=>{},1000)"]))
        })
        .unwrap();
    let other = pool.lease("x", || panic!("duplicate start")).unwrap();
    let ExternalProcess::Owned(proc) = &*lease else {
        panic!()
    };
    let pid = proc.id();
    let observed = broker.borrow(pid).unwrap();
    drop(observed);
    drop(lease);
    assert!(!exited(pid));
    drop(other);
    until(Duration::from_millis(500), || exited(pid));
}
#[test]
fn win32_utf16_argv() {
    let d = tempdir().unwrap();
    let args = ["引号\" 及空格", r"C:\测试 目录\", "", "a&b"];
    let mut argv = vec![
        "-e",
        r#"require('fs').writeFileSync('argv.json',JSON.stringify(process.argv.slice(1)))"#,
    ];
    argv.extend(args);
    let mut child = JobBroker
        .spawn(Path::new("node.exe"), &argv, Some(d.path()))
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&fs::read(d.path().join("argv.json")).unwrap())
            .unwrap(),
        args
    );
}
