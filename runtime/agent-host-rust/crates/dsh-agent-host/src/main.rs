use dsh_agent_host::{
    Result, VERSION,
    daemon::{self, Frontend},
};
use dsh_os::{InstanceError, InstanceGuard, process_alive};
use dsh_types::HostJsonV1;
use reqwest::Client;
use serde_json::{Value, json};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::{Duration, Instant},
};
use tokio::time::sleep;

const USAGE: &str = "dsh-agent-host start [--reconnect] [--data DIR] [--tray | --no-tray] [--launch-ui EXE] [--json]\ndsh-agent-host daemon [--reconnect] [--data DIR] [--tray | --no-tray] [--launch-ui EXE]\ndsh-agent-host status [--json] [--data DIR]\ndsh-agent-host stop [--data DIR] [--expect-exe PATH]\ndsh-agent-host peers-mcp [CONFIG | --data DIR]\ndsh-agent-host --version";
struct Options {
    action: String,
    root: PathBuf,
    json: bool,
    reconnect: bool,
    tray: Option<bool>,
    expect_exe: Option<PathBuf>,
    ui: Option<PathBuf>,
}
impl Options {
    fn parse(action: String, mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<Self> {
        let mut data = None;
        let mut json = false;
        let mut reconnect = false;
        let mut tray = None;
        let mut ui = None;
        let mut expect_exe = None;
        let launches = matches!(action.as_str(), "daemon" | "start");
        while let Some(arg) = args.next() {
            let mut path = || -> Result<PathBuf> {
                Ok(std::path::absolute(
                    args.next().filter(|p| !p.is_empty()).ok_or(USAGE)?,
                )?)
            };
            match arg.to_str() {
                Some("--reconnect") if launches => reconnect = true,
                Some("--expect-exe") if action == "stop" && expect_exe.is_none() => {
                    expect_exe = Some(path()?)
                }
                Some("--data") if data.is_none() => data = Some(path()?),
                Some("--json") if matches!(action.as_str(), "start" | "status") => json = true,
                Some("--tray" | "--no-tray") if launches && tray.is_none() => {
                    tray = Some(arg == "--tray")
                }
                Some("--launch-ui") if launches && ui.is_none() => {
                    let raw = args.next().ok_or(USAGE)?;
                    ui = Some(dsh_agents::server::ui_executable(Path::new(&raw))?);
                }
                _ if action == "peers-mcp" && data.is_none() && !arg.is_empty() => {
                    data = Some(std::path::absolute(arg)?)
                }
                _ => return Err(USAGE.into()),
            }
        }
        let root = match data {
            Some(dir) => dir,
            None => env::home_dir()
                .ok_or("missing home directory")?
                .join(".dsh-go/agents"),
        };
        Ok(Self {
            action,
            root,
            json,
            reconnect,
            tray,
            expect_exe,
            ui,
        })
    }
    fn target(&self) -> Result<PathBuf> {
        match &self.ui {
            Some(path) => Ok(path.clone()),
            None => Ok(env::current_exe()?.with_file_name("dsh_go.exe")),
        }
    }
    fn check_reconnect(&self) -> Result<()> {
        if self.reconnect && self.root.join("stopped.json").try_exists()? {
            return Err("host explicitly stopped".into());
        }
        Ok(())
    }
    fn daemon(&self) -> Result<ExitCode> {
        let guard = match InstanceGuard::acquire(&self.root) {
            Ok(g) => g,
            Err(InstanceError::AlreadyRunning) => return Ok(ExitCode::from(3)),
            Err(e) => return Err(e.into()),
        };
        // A user stop can win between the UI probe and acquiring the instance lock.
        self.check_reconnect()?;
        let restart = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(daemon::run(
                &self.root,
                &guard,
                0,
                self.tray.unwrap_or(false),
                Frontend::Flutter(self.target()?.into()),
            ))?;
        drop(guard);
        if let Some((ui, _web)) = restart {
            runtime()?.block_on(self.spawn(&client()?, &ui))?;
        }
        Ok(ExitCode::SUCCESS)
    }
    async fn spawn(&self, c: &Client, ui: &Path) -> Result<Value> {
        let mut cmd = Command::new(env::current_exe()?);
        #[cfg(windows)]
        {
            use std::os::windows::{io::AsRawHandle, process::CommandExt};
            use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
            // Inheritable CLI pipes otherwise keep Flutter waiting for EOF after start exits.
            for raw in [
                io::stdin().as_raw_handle(),
                io::stdout().as_raw_handle(),
                io::stderr().as_raw_handle(),
            ] {
                let h = HANDLE(raw);
                if !h.is_invalid() {
                    unsafe {
                        SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, Default::default())?;
                    }
                }
            }
            cmd.creation_flags(0x08000000);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.arg("daemon")
            .arg("--data")
            .arg(&self.root)
            .arg(if self.tray == Some(true) {
                "--tray"
            } else {
                "--no-tray"
            });
        if self.reconnect || self.action == "daemon" {
            cmd.arg("--reconnect");
        }
        // A headless host can start without a sibling UI and register one later.
        if self.ui.is_some() || ui.is_file() {
            cmd.arg("--launch-ui").arg(ui);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(info) = self.probe(c).await? {
                return Ok(info);
            }
            if let Some(status) = child.try_wait()?
                && status.code() != Some(3)
            {
                return Err(format!("daemon exited before ready ({status})").into());
            }
            if Instant::now() >= end {
                return Err("host readiness timed out".into());
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
    async fn probe(&self, c: &Client) -> Result<Option<Value>> {
        let bytes = match fs::read(self.root.join("host.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let Ok(meta) = serde_json::from_slice::<HostJsonV1>(&bytes) else {
            return Ok(None);
        };
        let Some(port) = meta
            .url
            .strip_prefix("http://127.0.0.1:")
            .and_then(|p| p.parse::<u16>().ok())
        else {
            return Ok(None);
        };
        if !process_alive(meta.pid) {
            return Ok(None);
        }
        let Ok(res) = c
            .get(format!("{}/dsh-go/v1/host?ping=1", meta.url))
            .bearer_auth(&meta.token)
            .send()
            .await
        else {
            return Ok(None);
        };
        let v = res.error_for_status()?.json::<Value>().await?;
        if !matches_host(&v, meta.pid) {
            return Err("host identity mismatch".into());
        }
        if let Some(expected) = &self.expect_exe {
            let actual = v["executable"]
                .as_str()
                .or_else(|| v["program"].as_str())
                .map(Path::new);
            let recorded = meta.executable.as_deref().or(meta.program.as_deref());
            if !actual.is_some_and(|path| same_executable(path, expected))
                || recorded.is_some_and(|path| !same_executable(path, expected))
            {
                return Ok(Some(json!({"skipped":true})));
            }
        }
        // Flutter's AgentHostPlace parses the same URL from stdout and host.json.
        Ok(Some(json!({
            "v":1,"port":port,"url":meta.url,"token":meta.token,"pid":meta.pid,
            "hostId":v["hostId"],"engine":v["engine"],"tray":v["trayOwned"]
        })))
    }
    async fn stop(&self, c: &Client) -> Result<ExitCode> {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(info) = self.probe(c).await? {
                if info["skipped"] == true {
                    eprintln!("skipped: running host executable does not match --expect-exe");
                    return Ok(ExitCode::SUCCESS);
                }
                post(c, &info, json!({"action":"stop"})).await?;
                let pid = info["pid"].as_u64().ok_or("missing host pid")? as u32;
                while process_alive(pid) {
                    if Instant::now() >= end {
                        return Err("host shutdown timed out".into());
                    }
                    sleep(Duration::from_millis(10)).await;
                }
                return Ok(ExitCode::SUCCESS);
            }
            // A daemon holding the lock may not have published its endpoint yet.
            match InstanceGuard::acquire(&self.root) {
                Ok(_guard) => {
                    if self.expect_exe.is_some() {
                        eprintln!("skipped: no running host");
                        return Ok(ExitCode::SUCCESS);
                    }
                    let marker = self.root.join("stopped.json");
                    if !marker.try_exists()? {
                        fs::write(marker, br#"{"action":"stop"}"#)?;
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                Err(InstanceError::AlreadyRunning) => {
                    if Instant::now() >= end {
                        return Err("host shutdown timed out waiting for instance lock".into());
                    }
                    sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    async fn run(&self) -> Result<ExitCode> {
        self.check_reconnect()?;
        let c = client()?;
        if self.action == "stop" {
            return self.stop(&c).await;
        }
        let current = self.probe(&c).await?;
        let info = match current {
            Some(info) => {
                if self.ui.is_some() || self.tray == Some(true) {
                    let ui = self.target()?;
                    if self.ui.is_some() || ui.is_file() {
                        post(&c, &info, json!({"action":"register-ui","executable":ui})).await?;
                    }
                }
                info
            }
            None if self.action == "start" => self.spawn(&c, &self.target()?).await?,
            None => {
                println!(
                    "{}",
                    if self.json {
                        r#"{"v":1,"running":false}"#
                    } else {
                        "not running"
                    }
                );
                return Ok(ExitCode::FAILURE);
            }
        };
        if self.json {
            println!("{info}")
        } else {
            println!(
                "running: http://127.0.0.1:{} (pid {}, version {VERSION})",
                info["port"], info["pid"]
            );
        }
        Ok(ExitCode::SUCCESS)
    }
}
fn same_executable(actual: &Path, expected: &Path) -> bool {
    let (Ok(actual), Ok(expected)) = (dunce::canonicalize(actual), dunce::canonicalize(expected))
    else {
        return false;
    };
    actual == expected
        || matches!((actual.to_str(),expected.to_str()),(Some(a),Some(b)) if a.to_lowercase()==b.to_lowercase())
}
fn matches_host(v: &Value, pid: u32) -> bool {
    v["pid"] == pid
        && v["v"] == 1
        && v["engine"] == "rust"
        && v["version"].as_str().is_some_and(|s| !s.trim().is_empty())
}
fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}
fn client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?)
}
async fn post(c: &Client, info: &Value, body: Value) -> Result<()> {
    let res = c
        .post(format!("http://127.0.0.1:{}/dsh-go/v1/host", info["port"]))
        .bearer_auth(
            info["token"]
                .as_str()
                .ok_or_else(|| io::Error::other("missing host token"))?,
        )
        .json(&body)
        .send()
        .await?;
    if !res.status().is_success() {
        let v = res.json::<Value>().await?;
        return Err(v["error"]["message"].to_string().into());
    }
    Ok(())
}
fn main() -> Result<ExitCode> {
    let mut args = env::args_os().skip(1);
    let action = args
        .next()
        .and_then(|s| s.into_string().ok())
        .ok_or(USAGE)?;
    match action.as_str() {
        "--version" => println!("dsh-agent-host {VERSION}"),
        "--help" | "-h" => println!("{USAGE}"),
        "peers-mcp" => {
            let root = Options::parse(action, args)?.root;
            dsh_agents::run_peers_mcp_stdio(if root.is_dir() {
                root.join("peers-mcp.json")
            } else {
                root
            })?;
        }
        "daemon" => return Options::parse(action, args)?.daemon(),
        "start" | "stop" | "status" => {
            return runtime()?.block_on(Options::parse(action, args)?.run());
        }
        _ => return Err(USAGE.into()),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_requires_complete_rust_host_identity() {
        let valid = json!({"pid":42,"v":1,"engine":"rust","version":"1.2.3"});
        assert!(matches_host(&valid, 42));
        assert!(!matches_host(&valid, 43));
        for field in ["pid", "v", "engine", "version"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(!matches_host(&missing, 42), "missing {field}");
        }
        for (field, value) in [
            ("v", json!(2)),
            ("engine", json!("other")),
            ("version", json!(" \t")),
            ("version", json!(123)),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(!matches_host(&invalid, 42), "invalid {field}");
        }
    }
}
