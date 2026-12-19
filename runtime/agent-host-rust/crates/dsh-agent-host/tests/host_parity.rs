use serde_json::{Value, json};
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
const EXE: &str = env!("CARGO_BIN_EXE_dsh-agent-host");
struct Host(tempfile::TempDir);
impl Host {
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn cli(&self, args: &[&str]) -> Value {
        let out = Command::new(EXE)
            .args(args)
            .arg("--data")
            .arg(self.root())
            .output()
            .unwrap();
        assert!(
            out.status.success() || (args[0] == "status" && out.status.code() == Some(1)),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if args[0] == "stop" {
            return Value::Null;
        }
        assert_eq!(out.stdout.iter().filter(|&&c| c == b'\n').count(), 1);
        serde_json::from_slice(&out.stdout).unwrap()
    }
    #[cfg(windows)]
    fn isolated_start(&self) -> Value {
        let out = Command::new(EXE)
            .args(["start", "--no-tray", "--json", "--data"])
            .arg(self.root())
            .env("HOME", self.root())
            .env("USERPROFILE", self.root())
            .env("PATH", self.root())
            .env("APPDATA", self.root())
            .env("LOCALAPPDATA", self.root())
            .env_remove("PNPM_HOME")
            .output()
            .unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn status(&self) -> Value {
        self.cli(&["status", "--json"])
    }
    fn successor(&self, old: &Value) -> Value {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let current = self.status();
            if current["pid"].is_number() && current["pid"] != old["pid"] {
                return current;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        if self.root().join("host.json").exists() {
            let _ = Command::new(EXE)
                .args(["stop", "--data"])
                .arg(self.root())
                .output();
        }
    }
}
async fn request(info: &Value, path: &str, body: Value) -> Value {
    let url = format!("http://127.0.0.1:{}/dsh-go/v1/{path}", info["port"]);
    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let r = if body.is_null() {
        c.get(url)
    } else {
        c.post(url).json(&body)
    }
    .bearer_auth(info["token"].as_str().unwrap())
    .send()
    .await
    .unwrap();
    let status = r.status();
    let v: Value = r.json().await.unwrap();
    assert!(status.is_success(), "{status} {}", v["error"]["code"]);
    v
}
#[test]
fn offline_stop_waits_for_instance_lock_and_blocks_only_reconnect() {
    let h = Host(tempfile::tempdir().unwrap());
    let guard = dsh_os::InstanceGuard::acquire(h.root()).unwrap();
    let marker = h.root().join("stopped.json");
    let mut stop = Command::new(EXE)
        .args(["stop", "--data"])
        .arg(h.root())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(stop.try_wait().unwrap().is_none());
    assert!(!marker.exists());
    drop(guard);
    assert!(stop.wait().unwrap().success());
    assert!(marker.exists());
    for action in ["start", "daemon"] {
        let result = Command::new(EXE)
            .args([action, "--reconnect", "--data"])
            .arg(h.root())
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("explicitly stopped"));
    }
    h.cli(&["start", "--json", "--no-tray"]);
    assert!(!marker.exists());
}

#[tokio::test]
async fn split_lifetime() {
    assert_eq!(
        Command::new(EXE).arg("--version").output().unwrap().stdout,
        b"dsh-agent-host 2.1.2\n"
    );
    let h = Host(tempfile::tempdir().unwrap());
    let a = h.cli(&["start", "--json", "--no-tray"]);
    assert_eq!(a["v"], 1);
    assert_eq!(a["tray"], false);
    assert_eq!(a["engine"], "rust");
    assert_eq!(a["url"], format!("http://127.0.0.1:{}", a["port"]));
    assert!(a["hostId"].is_string());
    assert_eq!(h.cli(&["start", "--json"])["pid"], a["pid"]);
    assert_eq!(h.status()["pid"], a["pid"]);
    let s = request(&a, "host", Value::Null).await;
    for route in ["host", "agent-host"] {
        let ping = request(&a, &format!("{route}?ping=1"), Value::Null).await;
        assert_eq!(ping["v"].as_i64(), Some(1));
        assert!(
            ping["version"]
                .as_str()
                .is_some_and(|v| !v.trim().is_empty())
        );
        let status = request(&a, route, Value::Null).await;
        assert_eq!(status["v"], 1);
        assert_eq!(status["version"], ping["version"]);
        assert_eq!(ping["program"], status["executable"]);
        assert_eq!(status["program"], ping["program"]);
        let meta: Value =
            serde_json::from_slice(&std::fs::read(h.root().join("host.json")).unwrap()).unwrap();
        assert_eq!(meta["program"], status["program"]);
        assert_eq!(meta["executable"], status["program"]);
        assert_eq!(status["engine"], "rust");
        assert_eq!(status["trayOwned"], false);
        assert_eq!(
            Path::new(status["executable"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            Path::new(EXE).canonicalize().unwrap()
        );
    }
    assert_eq!(s["activeSessions"], 0);
    assert_eq!(s["installed"], true);
    assert_eq!(s["pid"], a["pid"]);
    let gateway = request(&a, "gateway", Value::Null).await;
    assert!(
        gateway["firewall"].is_null()
            || matches!(
                gateway["firewall"].as_str(),
                Some("allowed" | "blocked" | "missing")
            )
    );
    assert_eq!(s["autostart"]["supported"], cfg!(windows));
    assert_eq!(
        request(&a, "host", json!({"action":"register-ui","executable":EXE})).await["trayOwned"],
        false
    );
    assert_eq!(
        request(&a, "agent-host", json!({"action":"restart-idle"})).await["restarting"],
        true
    );
    let b = h.successor(&a);
    assert_eq!(b["hostId"], a["hostId"]);
    request(&b, "host", json!({"action":"restart"})).await;
    let c = h.successor(&b);
    h.cli(&["stop"]);
    assert!(!h.root().join("host.json").exists());
    assert!(h.root().join("stopped.json").exists());
    let auto = Command::new(EXE)
        .args(["start", "--reconnect", "--data"])
        .arg(h.root())
        .output()
        .unwrap();
    assert!(!auto.status.success());
    assert!(String::from_utf8_lossy(&auto.stderr).contains("stopped"));
    assert!(!h.root().join("host.json").exists());
    assert_ne!(c["pid"], b["pid"]);
    for info in [a, b, c] {
        assert!(!dsh_os::process_alive(info["pid"].as_u64().unwrap() as u32));
    }
}
#[cfg(windows)]
#[tokio::test]
async fn web_and_noise_tunnel() {
    use std::{env, fs};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = Host(tempfile::tempdir().unwrap());
    let root = h.root();
    fs::write(root.join("fixture.cjs"),r#"
const http=require('node:http');
if(process.argv[2]==='install'){
 require('node:fs').writeFileSync(require('node:path').join(__dirname,'installed'),process.argv.slice(2).join(' '));
 process.exit(0);
}
if(process.argv[2]==='--version'){console.log('2.1.fixture');process.exit(0)}
if(process.argv.slice(2).join(' ')!=='web --host 127.0.0.1 --port 0 --no-open') process.exit(2);
const fs=require('node:fs');
if (!fs.existsSync('release')) {
 fs.writeFileSync('worker', String(process.pid));
 while (!fs.existsSync('release')) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,10);
}
const s=http.createServer((req,res)=>{
 if(req.url==='/bytes') return res.end('through-noise');
 if(new URL(req.url,'http://localhost').searchParams.get('token')==='fixture+ok')return res.writeHead(303,{'Set-Cookie':'dsh-auth-fixture=ok'}).end();
 res.writeHead(401).end();
});
s.listen(0,'127.0.0.1',()=>console.log(`Ready http://localhost:${s.address().port}/?x=1&token=fixture%2Bok&y=2`));
"#).unwrap();
    fs::write(root.join("dsh.cmd"), "@node \"%~dp0fixture.cjs\" %*\r\n").unwrap();
    fs::copy(root.join("dsh.cmd"), root.join("npm.cmd")).unwrap();
    let path = env::join_paths(
        std::iter::once(root.to_owned()).chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = Command::new(EXE)
        .args(["start", "--json", "--no-tray", "--data"])
        .arg(root)
        .env("USERPROFILE", root)
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(out.status.success());
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    let status = request(&info, "dsh", json!({"action":"install"})).await;
    assert_eq!(
        fs::read_to_string(root.join("installed")).unwrap().trim(),
        "install --global --no-audit --no-fund --save-exact --include=optional @deepseek-ai/dsh@latest"
    );
    assert_eq!(status["running"], false);
    let state = request(&info, "gateway", json!({"action":"pair"})).await;
    let peer = dsh_protocol::gateway::GatewayManager::load(
        &root.join("peer"),
        "peer".into(),
        "2.1.0".into(),
        "fixture".into(),
    )
    .unwrap();
    let (conn, _) = peer
        .join(state["pairing"]["link"].as_str().unwrap())
        .await
        .unwrap();
    // Keep cmd alive until the remote has cancelled; only the worker owns the listener.
    fs::write(root.join("dsh.cmd"), r#"@echo off
if not "%~1"=="web" goto direct
if exist release goto direct
start "" /b node "%~dp0fixture.cjs" %*
node -e "while (!require('fs').existsSync('release')) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,10)"
exit /b
:direct
node "%~dp0fixture.cjs" %*
"#).unwrap();
    let first = conn.wire.open("dsh").unwrap();
    let wait = async |ready: &dyn Fn() -> bool| {
        tokio::time::timeout(Duration::from_secs(6), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
    };
    let pid_file = root.join("dsh/web.pid");
    wait(&|| {
        fs::read_to_string(root.join("worker")).is_ok_and(|s| !s.is_empty()) && pid_file.exists()
    })
    .await
    .expect("worker started");
    let worker = fs::read_to_string(root.join("worker")).unwrap();
    let launcher = fs::read_to_string(&pid_file).unwrap().parse().unwrap();
    assert!(dsh_os::process_alive(launcher));
    first.reset("cancelled during startup");
    fs::write(root.join("release"), "").unwrap();
    wait(&|| {
        !dsh_os::process_alive(launcher)
            && fs::read_to_string(&pid_file).ok().as_ref() == Some(&worker)
    })
    .await
    .expect("launcher exited and worker published");
    // Recovery must not require a second launch even with stale on-disk identity.
    fs::write(&pid_file, launcher.to_string()).unwrap();
    for _ in 0..2 {
        let mut stream = conn.wire.open("dsh").unwrap();
        stream
            .write_all(b"GET /bytes HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut bytes = String::new();
        tokio::time::timeout(Duration::from_secs(8), stream.read_to_string(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert!(bytes.starts_with("HTTP/1.1 200") && bytes.ends_with("through-noise"));
        let web = request(&info, "dsh", json!({"action":"start"})).await;
        assert_eq!(web["installed"], true);
        assert_eq!(web["running"], true);
        assert_eq!(web["version"], "2.1.fixture");
        assert_eq!(web["pid"], worker.parse::<u32>().unwrap());
        assert!(web["port"].is_number() && web["token"] == "fixture+ok");
        let status = request(&info, "dsh", Value::Null).await;
        assert_eq!(web["pid"], status["pid"]);
        assert_eq!(web["port"], status["port"]);
    }
    let stopped = request(&info, "dsh", json!({"action":"stop"})).await;
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["running"], false);
    assert_eq!(
        request(&info, "dsh", json!({"action":"stop"})).await["stopped"],
        false
    );
    let first = request(&info, "dsh", json!({"action":"restart"})).await;
    let next = request(&info, "dsh", json!({"action":"restart"})).await;
    assert_eq!(next["running"], true);
    assert_ne!(first["pid"], next["pid"]);
    let pid = fs::read_to_string(root.join("dsh/web.pid"))
        .unwrap()
        .parse()
        .unwrap();
    request(&info, "host", json!({"action":"restart"})).await;
    let successor = h.successor(&info);
    let status = request(&successor, "dsh", Value::Null).await;
    assert_eq!(status["pid"], pid);
    assert_eq!(status["managed"], true);
    h.cli(&["stop"]);
    assert!(!dsh_os::process_alive(pid));
    assert!(!root.join("dsh/web.pid").exists());
}
#[test]
fn peers_stdio() {
    use std::{io::Write, process::Stdio};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("peers-mcp.json"),
        r#"{"url":"http://127.0.0.1:12345","token":"fixture"}"#,
    )
    .unwrap();
    let mut p = Command::new(EXE)
        .args(["peers-mcp", "--data"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        p.stdin.take().unwrap(),
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
    )
    .unwrap();
    let out = p.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"]["tools"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
    );
}
#[cfg(windows)]
#[tokio::test]
async fn tray_register_and_quit() {
    use windows::{
        Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::*,
        },
        core::w,
    };
    let host = Host(tempfile::tempdir().unwrap());
    let ui = host.root().join("中文 fixture ui.exe");
    let source = host.root().join("stub.rs");
    std::fs::write(
        &source,
        r#"fn main() {
        std::fs::write(std::env::current_exe().unwrap().with_file_name("opened"), b"ok").unwrap();
    }"#,
    )
    .unwrap();
    assert!(
        Command::new("rustc")
            .arg(source)
            .arg("-o")
            .arg(&ui)
            .status()
            .unwrap()
            .success()
    );
    let a = host.cli(&["start", "--tray", "--json"]);
    let b = host.cli(&[
        "start",
        "--tray",
        "--json",
        "--launch-ui",
        ui.to_str().unwrap(),
    ]);
    assert_eq!(a["pid"], b["pid"]);
    assert_eq!(b["tray"], true);
    request(&a, "host", json!({"action":"restart"})).await;
    let restarted = host.successor(&a);
    assert!(!host.root().join("stopped.json").exists());
    let pid = restarted["pid"].as_u64().unwrap() as u32;
    let mut after = None;
    let hwnd = loop {
        let hwnd = unsafe { FindWindowExW(None, after, w!("dsh-Go.Desktop.Tray"), None) }.unwrap();
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        if owner == pid {
            break hwnd;
        }
        after = Some(hwnd);
    };
    unsafe {
        PostMessageW(
            Some(hwnd),
            WM_APP + 101,
            WPARAM(1),
            LPARAM(WM_LBUTTONUP as isize),
        )
    }
    .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !host.root().join("opened").exists() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(15));
    }
    unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.unwrap();
    while dsh_os::process_alive(pid) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(!host.root().join("host.json").exists());
    assert!(host.root().join("stopped.json").exists());
}

#[cfg(windows)]
#[tokio::test]
async fn reuse_remote_web_without_taking_ownership() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let h = Host(tempfile::tempdir().unwrap());
    let remote = h.root().join(".dsh-app-remote");
    std::fs::create_dir(&remote).unwrap();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    std::fs::write(remote.join("web.pid"), std::process::id().to_string()).unwrap();
    std::fs::write(
        remote.join("web.log"),
        format!("http://localhost:1/?token=old\nhttp://localhost:{port}/?token=mock"),
    )
    .unwrap();
    let serve = tokio::spawn(async move {
        let (mut socket, _) = server.accept().await.unwrap();
        let mut buf = [0; 512];
        let n = socket.read(&mut buf).await.unwrap();
        assert!(buf[..n].starts_with(b"GET /?token=mock "));
        socket
            .write_all(
                b"HTTP/1.1 302 Found\r\nSet-Cookie: dsh-auth-test=yes\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
    });
    // A blank process PATH cannot hide the live registry PATH. Shadow both commands
    // so the test neither invokes a real installer nor depends on the local CLI.
    std::fs::write(h.root().join("dsh.cmd"), "@echo fixture-remote\r\n").unwrap();
    std::fs::write(h.root().join("npm.cmd"), "@exit /b 1\r\n").unwrap();
    let info = h.isolated_start();
    let status = request(&info, "dsh", json!({"action":"start"})).await;
    assert_eq!(status["running"], true);
    assert_eq!(status["port"], port);
    assert_eq!(status["installed"], true);
    assert_eq!(status["version"], "fixture-remote");
    assert_eq!(status["managed"], false);
    serve.await.unwrap();
    let res = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{}/dsh-go/v1/dsh", info["port"]))
        .bearer_auth(info["token"].as_str().unwrap())
        .json(&json!({"action":"install"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 502);
    assert_eq!(
        res.json::<Value>().await.unwrap()["error"]["code"],
        "install-failed"
    );
    h.cli(&["stop"]);
    assert!(remote.join("web.pid").exists());
}

#[cfg(windows)]
#[tokio::test]
async fn flutter_first_run_catalog() {
    let h = Host(tempfile::tempdir().unwrap());
    // A blank process PATH no longer hides system-wide CLI installations.
    let mut paths = json!({});
    for id in [
        "claude",
        "codex",
        "acp:pi",
        "acp:dsh",
        "acp:agy",
        "acp:opencode",
        "acp:gemini",
        "acp:qwen",
    ] {
        paths[id] = json!(h.root().join("missing.exe"));
    }
    std::fs::write(h.root().join("cli-paths.json"), paths.to_string()).unwrap();
    let info = h.isolated_start();
    for (value, included) in [("0", false), ("1", true), ("false", false), ("true", true)] {
        let list = request(
            &info,
            &format!("agent-backends?mode=fast&wsl={value}"),
            Value::Null,
        )
        .await;
        assert_eq!(list["v"], 1);
        assert_eq!(list["wsl"].is_object(), included);
    }
    for endpoint in ["agent-backends?wsl=0", "agent-backends?refresh=1&wsl=0"] {
        let list = request(&info, endpoint, Value::Null).await;
        let rows = list["backends"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["checking"] == false));
        assert!(!rows.iter().any(|row| row["id"] == "dsh"));
        let backend = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(backend("acp:dsh")["kind"], "acp");
        assert_eq!(backend("claude")["label"], "Claude Agent");
        for id in ["claude", "codex", "acp:pi"] {
            assert_eq!(backend(id)["installed"], false);
            assert!(backend(id)["install"]["version"].is_string());
        }
    }
    let catalog = dsh_agents::catalog::Catalog::new(h.root().into(), false).unwrap();
    let spec = catalog.spec("acp:dsh", h.root().into(), None).unwrap();
    assert_eq!(spec.args, ["--profile", "acp"]);
}

#[tokio::test]
async fn invalid_ui_on_start_and_register() {
    let h = Host(tempfile::tempdir().unwrap());
    for ui in [
        h.root().join("missing.exe"),
        Path::new("relative.exe").into(),
    ] {
        let result = Command::new(EXE)
            .args(["start", "--data"])
            .arg(h.root())
            .arg("--launch-ui")
            .arg(ui)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("UI executable"));
        assert!(!h.root().join("host.json").exists());
    }
    let info = h.cli(&["start", "--json"]);
    for name in ["中文 UI.txt", "script.cmd"] {
        let ui = h.root().join(name);
        std::fs::write(&ui, b"fixture").unwrap();
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("{}/dsh-go/v1/host", info["url"].as_str().unwrap()))
            .bearer_auth(info["token"].as_str().unwrap())
            .json(&json!({"action":"register-ui","executable":ui}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert!(response.text().await.unwrap().contains("UI executable"));
    }
}

#[test]
fn expect_exe_stops_only_matching_installation() -> std::io::Result<()> {
    let a = Host(tempfile::tempdir()?);
    let b = Host(tempfile::tempdir()?);
    let other = b.root().join(Path::new(EXE).file_name().unwrap());
    std::fs::copy(EXE, &other)?;
    let running = a.cli(&["start", "--json", "--no-tray"]);
    let second = Command::new(&other)
        .args(["start", "--json", "--no-tray", "--data"])
        .arg(b.root())
        .output()?;
    assert!(second.status.success());
    let stop = |host: &Host| {
        Command::new(EXE)
            .args(["stop", "--data"])
            .arg(host.root())
            .arg("--expect-exe")
            .arg(&other)
            .output()
    };
    let skipped = stop(&a)?;
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert!(String::from_utf8_lossy(&skipped.stderr).contains("skipped"));
    assert!(!a.root().join("stopped.json").exists());
    assert_eq!(a.status()["pid"], running["pid"]);
    assert!(stop(&b)?.status.success());
    assert!(b.root().join("stopped.json").exists());
    assert_eq!(b.status()["running"], false);
    assert_eq!(a.status()["pid"], running["pid"]);
    Ok(())
}
