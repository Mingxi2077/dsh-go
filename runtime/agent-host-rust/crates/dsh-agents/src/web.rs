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
use serde_json::json;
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
pub(crate) struct Dsh {
    home: PathBuf,
    dir: PathBuf,
    pub(crate) child: Option<ManagedChild>,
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
        {
            ManagedChild::adopt(&format!(r"Local\dsh-web-{id}"), pid)?
        } else {
            None
        };
        #[cfg(unix)]
        let child = None;
        Ok(Self {
            home: env::home_dir().ok_or_else(|| io::Error::other("missing home directory"))?,
            dir,
            child,
            version: None,
        })
    }
    async fn probe(dir: &Path) -> Option<Endpoint> {
        let pid = fs::read_to_string(dir.join("web.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        if pid == 0 || !process_alive(pid) {
            return None;
        }
        let ep = launch(&fs::read_to_string(dir.join("web.log")).ok()?, pid)?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .ok()?;
        let response = client
            .get(format!("http://127.0.0.1:{}/", ep.port))
            .query(&[("token", &ep.token)])
            .send()
            .await
            .ok()?;
        (matches!(response.status().as_u16(), 302 | 303)
            && response
                .headers()
                .get_all(SET_COOKIE)
                .iter()
                .any(|v| v.as_bytes().starts_with(b"dsh-auth-")))
        .then_some(ep)
    }
    async fn running(&self) -> Option<Endpoint> {
        if let Some(ep) = Self::probe(&self.dir).await {
            return Some(ep);
        }
        Self::probe(&self.home.join(".dsh-app-remote"))
            .await
            .map(|mut ep| {
                ep.managed = false;
                ep
            })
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
        self.child = Some(child);
        Ok(())
    }
    async fn start(&mut self) -> Result<Endpoint, ChannelError> {
        if let Some(ep) = self.running().await {
            return Ok(ep);
        }
        let vars = cli_env::current();
        let program = find("dsh", &self.home, &vars)
            .ok_or_else(|| err("not-installed", "DSH is not installed on this computer"))?;
        self.spawn(&program, vars)
            .map_err(|e| err("start-failed", e))?;
        let end = Instant::now() + Duration::from_secs(55);
        loop {
            if let Some(ep) = Self::probe(&self.dir).await {
                return Ok(ep);
            }
            let child = self
                .child
                .as_mut()
                .ok_or_else(|| err("stopped", "DSH Web stopped"))?;
            let exit = child.try_wait()?;
            // A Windows .cmd launcher can exit before its web process publishes the URL.
            #[cfg(windows)]
            let exit = if exit.is_some()
                && let Some(pid) = child.process_ids()?.first()
            {
                let file = self.dir.join("web.pid");
                let live = pid.to_string();
                if fs::read_to_string(&file)? != live {
                    save(&file, live.as_bytes())?;
                }
                None
            } else {
                exit
            };
            if exit.is_some() || Instant::now() >= end {
                self.stop()?;
                return Err(err(
                    "start-failed",
                    match exit {
                        Some(s) => format!("dsh web exited ({s})"),
                        None => "dsh web login probe timed out".into(),
                    },
                ));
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
        let mut ep = if ready {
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
        let dir = self.dir.clone();
        let remote = self.home.join(".dsh-app-remote");
        let (managed, external, version) = tokio::join!(
            async {
                if ep.is_none() {
                    tokio::time::timeout_at(end, Self::probe(&dir))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                }
            },
            async {
                if ep.as_ref().is_none_or(|e| e.managed) {
                    tokio::time::timeout_at(end, Self::probe(&remote))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                }
            },
            async {
                if let Some(path) = &program {
                    tokio::time::timeout_at(end, self.version(path))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                }
            }
        );
        ep = ep.or(managed);
        let mut result = json!({"v":1,"installed":program.is_some(),"version":version});
        if let (Some(local), Some(other)) = (&ep, &external)
            && local.pid != other.pid
        {
            result["externalInstances"] = json!([{"kind":"web","pid":other.pid}]);
            result["dualInstance"] = true.into();
        }
        let ep = ep.or(external);
        result["running"] = ep.is_some().into();
        result["port"] = json!(ep.as_ref().map(|e| e.port));
        result["token"] = json!(ep.as_ref().map(|e| &e.token));
        if let Some(ep) = ep {
            result["managed"] = ep.managed.into();
            result["pid"] = ep.pid.into();
        }
        if action == "stop" {
            result["stopped"] = stopped.into();
        }
        Ok(result)
    }
    pub fn stop(&mut self) -> io::Result<bool> {
        let Some(child) = &mut self.child else {
            return Ok(false);
        };
        child.terminate()?;
        self.child = None;
        if let Err(e) = fs::remove_file(self.dir.join("web.pid"))
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
        #[cfg(windows)]
        if let Err(e) = fs::remove_file(self.dir.join("web.job"))
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
        Ok(true)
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
