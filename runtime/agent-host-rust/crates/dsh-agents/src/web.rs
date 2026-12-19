use crate::{
    ChannelError, Reply,
    cli_env::{self, Environment},
    drivers::output,
    err,
    files::save,
};
#[cfg(unix)]
use dsh_os::{ExternalProcess, JobBroker, ProcessBroker};
use dsh_os::{ManagedChild, process_alive};
use reqwest::{Client, Url, header::SET_COOKIE};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

struct Endpoint {
    port: u16,
    token: String,
    pid: u32,
    managed: bool,
}
fn launch(text: &str, pid: u32) -> Option<Endpoint> {
    text.split_whitespace().rev().find_map(|word| {
        let url = Url::parse(&word[word.find("http")?..]).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let port = url.port().filter(|p| *p > 0)?;
        let token = url
            .query_pairs()
            .find(|(k, v)| k == "token" && !v.is_empty())?
            .1
            .into_owned();
        Some(Endpoint {
            port,
            token,
            pid,
            managed: true,
        })
    })
}
fn find(name: &str, home: &Path, vars: &Environment) -> Option<PathBuf> {
    let path = vars
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| env::var_os("PATH"))
        .unwrap_or_default();
    let mut dirs: Vec<_> = env::split_paths(&path).collect();
    #[cfg(windows)]
    {
        dirs.extend(env::var_os("APPDATA").map(|p| PathBuf::from(p).join("npm")));
        dirs.push(home.join("AppData/Roaming/npm"));
        dirs.extend(env::var_os("PNPM_HOME").map(PathBuf::from));
        dirs.extend(env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("pnpm")));
    }
    #[cfg(unix)]
    {
        dirs.extend(
            [
                ".local/bin",
                ".npm-global/bin",
                ".npm/bin",
                ".local/share/pnpm",
                "Library/pnpm",
                "/usr/local/bin",
                "/opt/homebrew/bin",
            ]
            .map(|d| home.join(d)),
        );
        for (base, bin) in [
            (".nvm/versions/node", "bin"),
            (".local/share/fnm/node-versions", "installation/bin"),
        ] {
            if let Ok(entries) = fs::read_dir(home.join(base)) {
                dirs.extend(entries.flatten().map(|e| e.path().join(bin)));
            }
        }
    }
    dirs.extend([home.join(".volta/bin"), home.join(".bun/bin")]);
    let suffixes: &[&str] = if cfg!(windows) {
        &[".cmd", ".exe", ".bat"]
    } else {
        &[""]
    };
    dirs.into_iter()
        .filter(|p| p.is_absolute())
        .find_map(|dir| {
            suffixes
                .iter()
                .map(|suffix| dir.join(format!("{name}{suffix}")))
                .find(|p| p.is_file())
        })
}
// A daemon serves one Host. Keep the lease through dial, forwarding and cancellation,
// not just the short dsh_port() call. A second Host in-process can only delay sleep.
#[derive(Default)]
struct Tunnels {
    active: usize,
    released: Option<Instant>,
}
static TUNNELS: Mutex<Tunnels> = Mutex::new(Tunnels {
    active: 0,
    released: None,
});
struct Tunnel<'a>(&'a Mutex<Tunnels>);
impl<'a> Tunnel<'a> {
    fn acquire(state: &'a Mutex<Tunnels>) -> Self {
        state.lock().unwrap().active += 1;
        Self(state)
    }
}
impl Drop for Tunnel<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.active -= 1;
        state.released = Some(Instant::now());
    }
}
impl crate::HostHttpService {
    pub fn dsh_tunnel(&self) -> Result<impl Send + use<>, ChannelError> {
        Ok((self.hub.activity()?, Tunnel::acquire(&TUNNELS)))
    }
}

const IDLE_LIMIT: Duration = Duration::from_secs(15 * 60);

struct Owner {
    process: Option<ManagedChild>,
    used: Instant,
}
// The watchdog only borrows this owner. Explicit stop, handoff or replacement
// revokes it, even if a business probe is still awaiting a response.
pub(crate) struct WebChild(Arc<Mutex<Owner>>);
impl WebChild {
    fn new(process: Option<ManagedChild>, dir: &Path, limit: Duration) -> Self {
        let owned = process.is_some();
        let child = Self(Arc::new(Mutex::new(Owner {
            process,
            used: Instant::now(),
        })));
        // Arm on ownership, not on the first successful login: the requesting
        // stream can be cancelled while the Web process is still booting.
        if cfg!(windows) && owned {
            watch_idle(&child, dir.to_owned(), limit);
        }
        child
    }
    pub(crate) fn take(&self) -> Option<ManagedChild> {
        self.0.lock().unwrap().process.take()
    }
}
impl Owner {
    fn endpoint(&self, dir: &Path) -> io::Result<Option<Endpoint>> {
        #[cfg(windows)]
        if let Some(child) = &self.process {
            // The launcher and console host can both outlive the listener or exit first.
            let Some(mut ep) = launch(&fs::read_to_string(dir.join("web.log"))?, child.id()) else {
                return Ok(None);
            };
            let Some(pid) = listener_pid(ep.port, false) else {
                return Ok(None);
            };
            if !child.process_ids()?.contains(&pid) {
                return Ok(None);
            }
            let file = dir.join("web.pid");
            let live = pid.to_string();
            if fs::read_to_string(&file)? != live {
                save(&file, live.as_bytes())?;
            }
            ep.pid = pid;
            return Ok(Some(ep));
        }
        Ok(Dsh::endpoint(dir))
    }
    fn active(&mut self) -> io::Result<bool> {
        let Some(child) = &mut self.process else {
            return Ok(false);
        };
        #[cfg(windows)]
        {
            Ok(child.active_processes()? > 0)
        }
        #[cfg(unix)]
        {
            Ok(child.try_wait()?.is_none())
        }
    }
    fn idle(&self, tunnels: &Tunnels, limit: Duration) -> bool {
        self.process.is_some()
            && tunnels.active == 0
            && self.used.elapsed() >= limit
            && tunnels.released.is_none_or(|t| t.elapsed() >= limit)
    }
    fn stop(&mut self, dir: &Path) -> io::Result<bool> {
        let Some(child) = &mut self.process else {
            return Ok(false);
        };
        child.terminate()?;
        self.process = None;
        for file in [
            "web.pid",
            #[cfg(windows)]
            "web.job",
        ] {
            if let Err(e) = fs::remove_file(dir.join(file))
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        Ok(true)
    }
}

// CREATE_NO_WINDOW can put a system console host in the same Job. Do not
// mistake it for a user background job; any unknown extra process vetoes sleep.
#[cfg(windows)]
fn console_host(pid: u32) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
        fn QueryFullProcessImageNameW(
            handle: RawHandle,
            flags: u32,
            name: *mut u16,
            len: *mut u32,
        ) -> i32;
    }
    let raw = unsafe { OpenProcess(0x1000, 0, pid) }; // PROCESS_QUERY_LIMITED_INFORMATION
    if raw.is_null() {
        return false;
    }
    let _handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut name = [0u16; 260];
    let mut len = name.len() as u32;
    if unsafe { QueryFullProcessImageNameW(raw, 0, name.as_mut_ptr(), &mut len) } == 0 {
        return false;
    }
    let Ok(root) = env::var("SystemRoot") else {
        return false;
    };
    String::from_utf16_lossy(&name[..len as usize])
        .eq_ignore_ascii_case(&format!(r"{root}\System32\conhost.exe"))
}

#[cfg(windows)]
fn listener_pid(port: u16, require_idle: bool) -> Option<u32> {
    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(
            table: *mut u32,
            size: *mut u32,
            order: i32,
            family: u32,
            class: i32,
            reserved: u32,
        ) -> u32;
    }
    let mut size = 0;
    // AF_INET, TCP_TABLE_OWNER_PID_ALL. The table is one DWORD count followed
    // by MIB_TCPROW_OWNER_PID (six DWORDs); a changing size vetoes this check.
    if unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, 2, 5, 0) } != 122 {
        return None;
    }
    let mut table = vec![0u32; (size as usize).div_ceil(4)];
    if unsafe { GetExtendedTcpTable(table.as_mut_ptr(), &mut size, 0, 2, 5, 0) } != 0 {
        return None;
    }
    let mut listener = None;
    let (rows, _) = table[1..].as_chunks::<6>();
    for row in rows.iter().take(table[0] as usize) {
        if u16::from_be(row[2] as u16) != port {
            continue;
        }
        match row[0] {
            2 if listener.is_none() => listener = Some(row[5]), // LISTEN
            1 | 11 => (),                                       // CLOSED / TIME_WAIT
            2 => return None,
            _ if require_idle => return None,
            _ => (),
        }
    }
    listener
}
// Local Flutter clients bypass the gateway; neither they nor workers may be active.
#[cfg(windows)]
fn alone(child: &ManagedChild, port: u16) -> bool {
    listener_pid(port, true).is_some_and(|pid| {
        child.process_ids().is_ok_and(|ids| {
            ids.contains(&pid)
                && ids
                    .iter()
                    .all(|&p| p == pid || p == child.id() || console_host(p))
        })
    })
}
#[cfg(not(windows))]
fn alone(_: &ManagedChild, _: u16) -> bool {
    false
}

fn idle_sessions(value: &Value) -> bool {
    value["items"].as_array().is_some_and(|rows| {
        rows.iter()
            .all(|s| s["running"] == false && s["agentAvailable"] == false)
    })
}

async fn business_idle(ep: &Endpoint) -> Option<bool> {
    let (client, cookie) = Dsh::login(ep).await?;
    let call = |method: &'static str, args: Value| {
        let id = uuid::Uuid::new_v4().to_string();
        let request = client.post(format!("http://127.0.0.1:{}/api/{method}",ep.port))
            .header(reqwest::header::CONNECTION, "close")
            .header(reqwest::header::COOKIE, &cookie)
            .json(&json!({"type":"client-request","rpcId":id,"method":method,"payload":{"args":args}}));
        async move {
            let mut response: Value = request
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?
                .json()
                .await
                .ok()?;
            (response["type"] == "server-response"
                && response["rpcId"] == id
                && response["result"]["ok"] == true)
                .then(|| response["result"]["value"].take())
        }
    };
    Some(
        call("account/hasRunningAccountTasks", json!({})).await? == false
            && call("schedule/catalog", json!({})).await? == json!([])
            && idle_sessions(&call("session/list", json!({"_request":{}})).await?),
    )
}

fn watch_idle(child: &WebChild, dir: PathBuf, limit: Duration) {
    let owner = Arc::downgrade(&child.0);
    tokio::spawn(async move {
        let mut endpoint = None;
        let mut had_clients = false;
        loop {
            sleep(limit.min(Duration::from_secs(30))).await;
            let Some(owner) = owner.upgrade() else { break };
            if endpoint
                .as_ref()
                .is_none_or(|ep: &Endpoint| !process_alive(ep.pid))
            {
                let state = owner.lock().unwrap();
                if state.process.is_none() {
                    break;
                }
                endpoint = match state.endpoint(&dir) {
                    Ok(ep) => ep,
                    Err(e) => {
                        eprintln!("DSH endpoint: {e}");
                        continue;
                    }
                };
            }
            let Some(ep) = endpoint.as_ref() else {
                continue;
            };
            {
                let mut state = owner.lock().unwrap();
                let Some(process) = &state.process else { break };
                if !alone(process, ep.port) {
                    had_clients = true;
                    continue;
                }
                if had_clients {
                    state.used = Instant::now();
                    had_clients = false;
                }
                if !state.idle(&TUNNELS.lock().unwrap(), limit) {
                    continue;
                }
            }
            let idle = business_idle(ep).await == Some(true);
            // Let the probe's own loopback connection leave the TCP table
            // before the final no-clients check; never exempt a client by IP.
            if idle {
                sleep(Duration::from_millis(100)).await;
            }
            let mut state = owner.lock().unwrap();
            let tunnels = TUNNELS.lock().unwrap();
            if !idle
                || !state.idle(&tunnels, limit)
                || !state.process.as_ref().is_some_and(|p| alone(p, ep.port))
            {
                state.used = Instant::now();
                continue;
            }
            if let Err(e) = state.stop(&dir) {
                eprintln!("DSH idle stop: {e}")
            }
            break;
        }
    });
}

pub(crate) struct Dsh {
    home: PathBuf,
    dir: PathBuf,
    pub(crate) child: WebChild,
    boot: Option<tokio::task::JoinHandle<Result<Endpoint, ChannelError>>>,
    version: Option<(PathBuf, SystemTime, u64, String)>,
}
impl Dsh {
    pub fn new(root: &Path) -> io::Result<Self> {
        let dir = root.join("dsh");
        #[cfg(windows)]
        let child = if let Some(id) = fs::read_to_string(dir.join("web.job"))
            .ok()
            .and_then(|s| uuid::Uuid::parse_str(&s).ok())
            && let Some(pid) = fs::read_to_string(dir.join("web.pid"))
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|p| process_alive(*p))
                .or_else(|| {
                    // The launcher may have exited during a host restart. The TCP
                    // owner is only a candidate; adopt still checks Job membership.
                    let log = fs::read_to_string(dir.join("web.log")).ok()?;
                    listener_pid(launch(&log, 0)?.port, false)
                }) {
            ManagedChild::adopt(&format!(r"Local\dsh-web-{id}"), pid)?
        } else {
            None
        };
        #[cfg(unix)]
        let child = None;
        Ok(Self {
            home: env::home_dir().ok_or_else(|| io::Error::other("missing home directory"))?,
            child: WebChild::new(child, &dir, IDLE_LIMIT),
            boot: None,
            dir,
            version: None,
        })
    }
    fn live_pid(dir: &Path) -> Option<u32> {
        let pid = fs::read_to_string(dir.join("web.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        (pid != 0 && process_alive(pid)).then_some(pid)
    }
    fn logged_endpoint(dir: &Path, pid: u32) -> Option<Endpoint> {
        launch(&fs::read_to_string(dir.join("web.log")).ok()?, pid)
    }
    fn endpoint(dir: &Path) -> Option<Endpoint> {
        Self::logged_endpoint(dir, Self::live_pid(dir)?)
    }
    async fn probe(ep: Option<Endpoint>) -> Option<Endpoint> {
        let ep = ep?;
        Self::login(&ep).await?;
        Some(ep)
    }
    async fn login(ep: &Endpoint) -> Option<(Client, String)> {
        let client = Client::builder()
            .pool_max_idle_per_host(0)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .ok()?;
        let response = client
            .get(format!("http://127.0.0.1:{}/", ep.port))
            .header(reqwest::header::CONNECTION, "close")
            .query(&[("token", &ep.token)])
            .send()
            .await
            .ok()?;
        if !matches!(response.status().as_u16(), 302 | 303) {
            return None;
        }
        let cookie = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .find(|v| v.as_bytes().starts_with(b"dsh-auth-"))?
            .to_str()
            .ok()?
            .split(';')
            .next()?;
        Some((client, cookie.to_owned()))
    }
    async fn running(&self) -> io::Result<Option<Endpoint>> {
        let managed = self.child.0.lock().unwrap().endpoint(&self.dir)?;
        if let Some(ep) = Self::probe(managed).await {
            return Ok(Some(ep));
        }
        Ok(
            Self::probe(Self::endpoint(&self.home.join(".dsh-app-remote")))
                .await
                .map(|mut ep| {
                    ep.managed = false;
                    ep
                }),
        )
    }
    async fn version(&mut self, program: &Path) -> Option<String> {
        let meta = program.metadata().ok()?;
        let time = meta.modified().ok()?;
        if let Some((file, modified, len, v)) = &self.version
            && file == program
            && *modified == time
            && *len == meta.len()
        {
            return Some(v.clone());
        }
        let out = timeout(
            Duration::from_secs(15),
            output(
                Command::new(program)
                    .envs(cli_env::current())
                    .arg("--version"),
            ),
        )
        .await
        .ok()?
        .ok()?;
        if !out.status.success() {
            return None;
        }
        let v = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        self.version = Some((program.into(), time, meta.len(), v.clone()));
        Some(v)
    }
    async fn install(&mut self) -> Result<(), ChannelError> {
        let fail = |e: String| err("install-failed", e);
        let vars = cli_env::current();
        let npm = find("npm", &self.home, &vars)
            .ok_or_else(|| fail("npm is not installed or not on PATH".into()))?;
        let out = timeout(
            Duration::from_secs(270),
            output(Command::new(npm).envs(vars).args([
                "install",
                "--global",
                "--no-audit",
                "--no-fund",
                "--save-exact",
                "--include=optional",
                "@deepseek-ai/dsh@latest",
            ])),
        )
        .await
        .map_err(|_| fail("npm install timed out".into()))?
        .map_err(|e| fail(e.to_string()))?;
        if !out.status.success() {
            return Err(fail(format!(
                "npm install @deepseek-ai/dsh failed ({})",
                out.status
            )));
        }
        self.version = None;
        Ok(())
    }
    fn spawn(&mut self, program: &Path, vars: Environment) -> io::Result<()> {
        self.stop()?;
        fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        }
        let path = self.dir.join("web.log");
        save(&path, b"")?;
        #[cfg(windows)]
        dsh_os::private_acl(&path)?;
        let log = fs::OpenOptions::new().append(true).open(path)?;
        let args = ["web", "--host", "127.0.0.1", "--port", "0", "--no-open"];
        let mut cmd;
        #[cfg(windows)]
        {
            let batch = program.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
            });
            if batch {
                let line = dsh_os::batch_command_line(program, &args)?;
                use std::os::windows::process::CommandExt;
                cmd = std::process::Command::new("cmd.exe");
                let mut raw_args = std::ffi::OsString::from("/d /v:off /s /c ");
                raw_args.push(line);
                cmd.raw_arg(raw_args);
            } else {
                cmd = std::process::Command::new(program);
                cmd.args(args);
            }
        }
        #[cfg(not(windows))]
        {
            cmd = std::process::Command::new(program);
            cmd.args(args);
        }
        cmd.current_dir(&self.home)
            .envs(vars)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        #[cfg(windows)]
        let child = {
            let id = uuid::Uuid::new_v4();
            let child = ManagedChild::spawn_named(&mut cmd, &format!(r"Local\dsh-web-{id}"))?;
            save(&self.dir.join("web.job"), id.to_string().as_bytes())?;
            child
        };
        #[cfg(unix)]
        let ExternalProcess::Owned(child) = JobBroker.spawn_owned(&mut cmd)? else {
            unreachable!()
        };
        save(&self.dir.join("web.pid"), child.id().to_string().as_bytes())?;
        self.child = WebChild::new(Some(child), &self.dir, IDLE_LIMIT);
        Ok(())
    }
    async fn start(&mut self) -> Result<Endpoint, ChannelError> {
        self.child.0.lock().unwrap().used = Instant::now();
        // Only the waiter belongs to the request. A cancelled tunnel leaves the
        // boot task with Dsh, and the next request joins it instead of respawning.
        if self.boot.as_ref().is_none_or(|boot| boot.is_finished()) {
            self.boot = None;
            if let Some(ep) = self.running().await? {
                return Ok(ep);
            }
            if !self.child.0.lock().unwrap().active()? {
                let vars = cli_env::current();
                let program = find("dsh", &self.home, &vars)
                    .ok_or_else(|| err("not-installed", "DSH is not installed on this computer"))?;
                self.spawn(&program, vars)
                    .map_err(|e| err("start-failed", e))?;
            } else if Self::endpoint(&self.dir).is_some() {
                return Err(err("start-failed", "existing DSH Web did not answer"));
            }
            self.boot = Some(tokio::spawn(Self::boot(
                Arc::downgrade(&self.child.0),
                self.dir.clone(),
            )));
        }
        let result = self.boot.as_mut().expect("boot in progress").await;
        self.boot = None;
        result.map_err(crate::failed)?
    }
    async fn boot(
        owner: std::sync::Weak<Mutex<Owner>>,
        dir: PathBuf,
    ) -> Result<Endpoint, ChannelError> {
        let end = Instant::now() + Duration::from_secs(55);
        loop {
            let ep = {
                let owner = owner
                    .upgrade()
                    .ok_or_else(|| err("stopped", "DSH Web stopped"))?;
                let mut state = owner.lock().unwrap();
                let child = state
                    .process
                    .as_mut()
                    .ok_or_else(|| err("stopped", "DSH Web stopped"))?;
                let exit = child.try_wait()?;
                #[cfg(windows)]
                let exit = if exit.is_some() && child.active_processes()? > 0 {
                    None
                } else {
                    exit
                };
                if exit.is_some() || Instant::now() >= end {
                    state.stop(&dir)?;
                    return Err(err(
                        "start-failed",
                        match exit {
                            Some(s) => format!("dsh web exited ({s})"),
                            None => "dsh web login probe timed out".into(),
                        },
                    ));
                }
                state.endpoint(&dir)?
            };
            if let Some(ep) = Self::probe(ep).await {
                return Ok(ep);
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
    pub async fn port(&mut self) -> Result<u16, ChannelError> {
        Ok(self.start().await?.port)
    }
    pub async fn status(&mut self, action: &str) -> Reply {
        let stopped = matches!(action, "stop" | "restart") && self.stop()?;
        if action == "install" {
            self.install().await?;
        }
        let ready = matches!(action, "start" | "restart");
        let ep = if ready {
            Some(self.start().await?)
        } else {
            None
        };
        let budget = Duration::from_millis(if ready { 1000 } else { 2000 });
        let end = tokio::time::Instant::now() + budget;
        let home = self.home.clone();
        let program = tokio::time::timeout_at(
            end,
            tokio::task::spawn_blocking(move || find("dsh", &home, &cli_env::current())),
        )
        .await
        .ok()
        .transpose()
        .map_err(crate::failed)?
        .flatten();
        let mut result = self.probe_status(ep, program, end).await?;
        if action == "stop" {
            result["stopped"] = stopped.into();
        }
        Ok(result)
    }
    async fn probe_status(
        &mut self,
        mut ep: Option<Endpoint>,
        program: Option<PathBuf>,
        end: tokio::time::Instant,
    ) -> Reply {
        // Discover liveness before the probes consume their endpoints or exhaust the budget.
        let mut alive_unprobed = None;
        let local = if ep.is_none() {
            let mut owner = self.child.0.lock().unwrap();
            let local = owner.endpoint(&self.dir)?;
            if let Some(e) = &local {
                alive_unprobed = Some((true, Some(e.pid)));
            } else if owner.active()? {
                // During startup the Job may have outlived its launcher and have no listener yet.
                let launcher = owner
                    .process
                    .as_ref()
                    .map(ManagedChild::id)
                    .filter(|pid| process_alive(*pid));
                alive_unprobed = Some((true, launcher));
            } else if owner.process.is_none()
                && let Some(pid) = Self::live_pid(&self.dir)
            {
                alive_unprobed = Some((true, Some(pid)));
            }
            local
        } else {
            None
        };
        let remote = self.home.join(".dsh-app-remote");
        let external = if ep.as_ref().is_none_or(|e| e.managed)
            && let Some(pid) = Self::live_pid(&remote)
        {
            alive_unprobed.get_or_insert((false, Some(pid)));
            Self::logged_endpoint(&remote, pid)
        } else {
            None
        };
        let probe = async |candidate| {
            tokio::time::timeout_at(end, Self::probe(candidate))
                .await
                .ok()
                .flatten()
        };
        let (managed, external, version) = tokio::join!(probe(local), probe(external), async {
            if let Some(path) = &program {
                tokio::time::timeout_at(end, self.version(path))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            }
        });
        ep = ep.or(managed);
        let mut result = json!({"v":1,"installed":program.is_some(),"version":version});
        if let (Some(local), Some(other)) = (&ep, &external)
            && local.pid != other.pid
        {
            result["externalInstances"] = json!([{"kind":"web","pid":other.pid}]);
            result["dualInstance"] = true.into();
        }
        let ep = ep.or_else(|| {
            external.map(|mut e| {
                e.managed = false;
                e
            })
        });
        result["running"] = (ep.is_some() || alive_unprobed.is_some()).into();
        result["port"] = json!(ep.as_ref().map(|e| e.port));
        result["token"] = json!(ep.as_ref().map(|e| &e.token));
        if let Some(ep) = ep {
            result["managed"] = ep.managed.into();
            result["pid"] = ep.pid.into();
        } else if let Some((managed, pid)) = alive_unprobed {
            result["probeFailed"] = true.into();
            result["managed"] = managed.into();
            if let Some(pid) = pid {
                result["pid"] = pid.into();
            }
        }
        Ok(result)
    }
    pub fn stop(&mut self) -> io::Result<bool> {
        if let Some(boot) = self.boot.take() {
            boot.abort();
        }
        self.child.0.lock().unwrap().stop(&self.dir)
    }
}

#[test]
fn web_resolves_new_cli_from_live_path() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let program = home
        .path()
        .join(if cfg!(windows) { "dsh.cmd" } else { "dsh" });
    fs::write(&program, "")?;
    let vars =
        crate::cli_env::Environment::from([("PATH".into(), home.path().display().to_string())]);
    assert_eq!(find("dsh", home.path(), &vars), Some(program));
    Ok(())
}

#[test]
fn web_tunnels_release_exactly_once() {
    let leases = Mutex::new(Tunnels::default());
    let first = Tunnel::acquire(&leases);
    let second = Tunnel::acquire(&leases);
    assert_eq!(leases.lock().unwrap().active, 2);
    drop(second);
    assert_eq!(leases.lock().unwrap().active, 1);
    drop(first);
    let state = leases.lock().unwrap();
    assert_eq!(state.active, 0);
    assert!(state.released.is_some());
}

#[test]
fn web_unknown_or_live_session_prevents_sleep() {
    for row in [
        json!({}),
        json!({"running":false}),
        json!({"running":true,"agentAvailable":false}),
        json!({"running":false,"agentAvailable":true}),
    ] {
        assert!(!idle_sessions(&json!({"items":[row]})));
    }
    assert!(!idle_sessions(&Value::Null));
    assert!(idle_sessions(
        &json!({"items":[{"running":false,"agentAvailable":false}]})
    ));
}

#[tokio::test]
async fn web_live_listener_with_failed_probe_is_not_stopped()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let root = tempfile::tempdir()?;
    let mut web = Dsh::new(root.path())?;
    web.home = root.path().to_owned();
    let deadline = || tokio::time::Instant::now() + Duration::from_secs(2);
    let stopped = web.probe_status(None, None, deadline()).await?;
    assert_eq!(stopped["running"], false);
    assert!(stopped.get("probeFailed").is_none());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    for (dir, managed) in [
        (web.dir.clone(), true),
        (web.home.join(".dsh-app-remote"), false),
    ] {
        fs::create_dir(&dir)?;
        fs::write(dir.join("web.pid"), std::process::id().to_string())?;
        fs::write(
            dir.join("web.log"),
            format!("http://localhost:{port}/?token=fixture"),
        )?;
        let respond = async |response: &'static [u8]| {
            let (mut socket, _) = listener.accept().await?;
            let mut headers = BufReader::new(&mut socket).lines();
            while headers
                .next_line()
                .await?
                .is_some_and(|line| !line.is_empty())
            {}
            socket.write_all(response).await
        };
        for (ok, response) in [
            (false, &b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n"[..]),
            (true, &b"HTTP/1.1 303 See Other\r\nSet-Cookie: dsh-auth-fixture=ok\r\nContent-Length: 0\r\n\r\n"[..]),
        ] {
            let end = deadline();
            let (status, sent) = tokio::join!(
                web.probe_status(None, None, end),
                tokio::time::timeout_at(end, respond(response))
            );
            sent??;
            let status = status?;
            assert_eq!(status["running"], true);
            assert_eq!(status["managed"], managed);
            assert_eq!(status["pid"], std::process::id());
            if ok {
                assert!(status.get("probeFailed").is_none());
                assert_eq!(status["port"], port);
                assert_eq!(status["token"], "fixture");
            } else {
                assert_eq!(status["probeFailed"], true);
                assert_eq!(status.get("port"), Some(&Value::Null));
                assert_eq!(status.get("token"), Some(&Value::Null));
            }
        }
        fs::remove_file(dir.join("web.pid"))?;
    }
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn web_active_job_before_listener_is_not_stopped() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let mut web = Dsh::new(root.path())?;
    web.home = root.path().to_owned();
    fs::create_dir(&web.dir)?;
    fs::write(web.dir.join("web.log"), "")?;
    let mut cmd = std::process::Command::new("node");
    cmd.args(["-e", "setInterval(() => {}, 1000)"]);
    let name = format!(r"Local\dsh-web-{}", uuid::Uuid::new_v4());
    let child = ManagedChild::spawn_named(&mut cmd, &name)?;
    let pid = child.id();
    web.child = WebChild::new(Some(child), &web.dir, IDLE_LIMIT);
    let status = web
        .probe_status(None, None, tokio::time::Instant::now())
        .await?;
    assert!(web.stop()?);
    assert_eq!(status["pid"], pid);
    assert_eq!(status["running"], true);
    assert_eq!(status["managed"], true);
    assert_eq!(status["probeFailed"], true);
    assert_eq!(status["port"], Value::Null);
    assert_eq!(status["token"], Value::Null);
    Ok(())
}

#[test]
fn web_external_endpoint_has_no_stop_authority() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let mut web = Dsh::new(root.path())?;
    let external = root.path().join(".dsh-app-remote");
    fs::create_dir(&external)?;
    fs::write(external.join("web.pid"), std::process::id().to_string())?;
    assert!(
        !web.child
            .0
            .lock()
            .unwrap()
            .idle(&Tunnels::default(), Duration::ZERO)
    );
    assert!(!web.stop()?);
    assert!(external.join("web.pid").exists());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn web_watchdog_respects_remote_local_and_business_activity() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = &root.path().join("dsh");
    fs::create_dir(dir)?;
    fs::write(
        dir.join("fixture.cjs"),
        r#"
const fs=require('node:fs');
const server=require('node:http').createServer((req,res)=>{
 if(req.method==='GET')return res.writeHead(303,{'Set-Cookie':'dsh-auth-fixture=ok'}).end();
 if(req.headers.cookie!=='dsh-auth-fixture=ok')return res.writeHead(401).end();
 let data=''; req.on('data',c=>data+=c); req.on('end',()=>{
  const {method,rpcId}=JSON.parse(data);
  const running=!fs.existsSync('idle');
  const value={'account/hasRunningAccountTasks':false,'schedule/catalog':[],
    'session/list':{items:[{running,agentAvailable:false}]}}[method];
  if(method==='session/list') fs.writeFileSync('probed','');
  res.end(JSON.stringify({type:'server-response',rpcId,result:{ok:true,value}}));
 });
});
server.listen(0,'127.0.0.1',()=>fs.writeFileSync('port',String(server.address().port)));
"#,
    )?;
    let mut cmd = std::process::Command::new("node");
    cmd.current_dir(dir).arg("fixture.cjs");
    let id = uuid::Uuid::new_v4();
    fs::write(dir.join("web.job"), id.to_string())?;
    let process = ManagedChild::spawn_named(&mut cmd, &format!(r"Local\dsh-web-{id}"))?;
    let pid = process.id();
    let port: u16 = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(port) = fs::read_to_string(dir.join("port"))
                .ok()
                .and_then(|v| v.parse().ok())
            {
                break port;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    fs::write(dir.join("web.pid"), "0")?;
    fs::write(
        dir.join("web.log"),
        format!("http://localhost:{port}/?token=fixture"),
    )?;
    let adopted = Dsh::new(root.path())?
        .child
        .take()
        .expect("recover stale launcher at handoff");
    assert_eq!(adopted.id(), pid);
    drop(process);
    let limit = Duration::from_millis(120);
    let remote = Tunnel::acquire(&TUNNELS);
    let child = WebChild::new(Some(adopted), dir, limit);
    sleep(limit * 2).await;
    assert!(!dir.join("probed").exists());
    let local = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    drop(remote);
    sleep(limit * 3).await;
    assert!(!dir.join("probed").exists());
    drop(local);
    timeout(Duration::from_secs(5), async {
        while !dir.join("probed").exists() {
            sleep(limit).await
        }
    })
    .await?;
    sleep(limit * 2).await;
    assert!(process_alive(pid));
    assert_eq!(fs::read_to_string(dir.join("web.pid"))?, pid.to_string());
    fs::write(dir.join("idle"), "")?;
    timeout(Duration::from_secs(5), async {
        while process_alive(pid) {
            sleep(limit).await
        }
    })
    .await?;
    assert!(child.take().is_none());
    assert!(!dir.join("web.pid").exists());
    Ok(())
}
