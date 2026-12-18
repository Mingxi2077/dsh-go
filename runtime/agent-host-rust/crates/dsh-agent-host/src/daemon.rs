use crate::{Result, VERSION, gateway::Network};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use dsh_agents::server::HostControl;
use dsh_agents::{HostHttpService, Hub};
use dsh_os::InstanceGuard;
use dsh_protocol::{discovery::DISCOVERY_PORT, gateway::GatewayManager};
use dsh_storage::{CoreStore, RecoveryState};
use dsh_types::HostJsonV1;
use serde_json::{Value, json};
use std::{env, fs, io, net::Ipv4Addr, path::Path};
use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
};
use tokio::net::TcpListener;

pub enum Frontend {
    Desktop {
        open: fn(&Path) -> Result<()>,
        close: fn(&Path) -> Result<()>,
    },
    Flutter(RwLock<PathBuf>),
}
pub(crate) struct Control {
    pub root: PathBuf,
    pub ui: Frontend,
    tray: bool,
    id: String,
}
impl HostControl for Control {
    fn status(&self, ping: bool) -> io::Result<Value> {
        let mut v = json!({"installed":true,"trayOwned":self.tray,"hostId":self.id});
        if !ping {
            #[cfg(windows)]
            let on = match &self.ui {
                Frontend::Flutter(path) => dsh_os::autostart::host_enabled(
                    &env::current_exe()?,
                    &self.root,
                    path.read()
                        .map_err(|_| io::Error::other("UI path lock poisoned"))?
                        .as_path(),
                )?,
                Frontend::Desktop { .. } => dsh_os::autostart::enabled()?,
            };
            #[cfg(not(windows))]
            let on = false;
            v["autostart"] = json!({"supported":cfg!(windows),"on":on});
        }
        Ok(v)
    }
    #[cfg(windows)]
    fn autostart(&self, on: bool) -> io::Result<()> {
        let exe = env::current_exe()?;
        match &self.ui {
            Frontend::Desktop { .. } => dsh_os::autostart::set(&exe, on),
            Frontend::Flutter(path) => {
                dsh_os::autostart::set_host(&exe, &self.root, &path.read().unwrap(), on)
            }
        }
    }
    #[cfg(not(windows))]
    fn autostart(&self, _: bool) -> io::Result<()> {
        Err(io::Error::other("Windows autostart unavailable"))
    }
    fn register_ui(&self, executable: &Path) -> io::Result<()> {
        if let Frontend::Flutter(path) = &self.ui {
            let mut path = path
                .write()
                .map_err(|_| io::Error::other("UI path lock poisoned"))?;
            #[cfg(windows)]
            dsh_os::autostart::refresh_host(&env::current_exe()?, &self.root, executable)?;
            *path = executable.into();
        }
        Ok(())
    }
}
pub async fn run(
    root: &Path,
    guard: &InstanceGuard,
    port: u16,
    tray: bool,
    ui: Frontend,
) -> Result<Option<PathBuf>> {
    let stopped = root.join("stopped.json");
    if stopped.try_exists()? {
        fs::remove_file(stopped)?;
    }
    let path = root.join("host.json");
    if path.try_exists()? {
        fs::remove_file(&path)?;
    }
    let store = CoreStore::open_dir(root)?;
    let recovered = match store.recover() {
        RecoveryState::Ready(r) => r,
        RecoveryState::Unavailable(e) => return Err(e.into()),
        RecoveryState::Corrupted(e) => return Err(e.reason.into()),
    };
    if recovered.pending_deletes > 0 {
        store.retry_pending_deletes()?;
    }
    let control = Arc::new(Control {
        root: root.into(),
        ui,
        tray,
        id: recovered.host.0.clone(),
    });
    let hub = Hub::desktop(root, store, recovered.host)?;
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let gateway = GatewayManager::load(
        &root.join("gateway"),
        env::var("COMPUTERNAME").unwrap_or_else(|_| "dsh-Go".into()),
        VERSION.into(),
        token.clone(),
    )?;
    let server = gateway
        .listen((Ipv4Addr::UNSPECIFIED, port).into(), Some(DISCOVERY_PORT))
        .await?;
    let (network, rx) = Network::new(gateway, server.bound)?;
    let mut host = HostHttpService::new(hub, token.clone())?.with_gateway(network.clone());
    if matches!(control.ui, Frontend::Flutter(_)) {
        host = host.with_control(control.clone());
    } else {
        host = host.with_tray(tray);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    #[cfg(windows)]
    if let Frontend::Flutter(path) = &control.ui {
        dsh_os::autostart::refresh_host(
            &env::current_exe()?,
            root,
            path.read()
                .map_err(|_| io::Error::other("UI path lock poisoned"))?
                .as_path(),
        )?;
    }
    #[cfg(windows)]
    let tray = tray
        .then(|| crate::tray::Tray::start(control.clone(), host.clone()))
        .transpose()?;
    #[cfg(not(windows))]
    if tray {
        return Err("Windows tray unavailable".into());
    }
    if let Err(e) = guard.publish(&HostJsonV1 {
        v: 1,
        url: format!("http://{addr}"),
        token,
        pid: std::process::id(),
        version: VERSION.into(),
        build: "rust".into(),
    }) {
        #[cfg(windows)]
        if let Some(t) = tray {
            t.stop()?;
        }
        return Err(e.into());
    }
    let gateway_task = tokio::spawn(network.run(server, rx, host.clone()));
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let service = host.clone();
        tokio::spawn(async move {
            term.recv().await;
            service.shutdown()
        });
    }
    let signal = host.clone();
    tokio::spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => signal.shutdown(),
            Err(e) => eprintln!("control signal: {e}"),
        }
    });
    let served = host.serve(listener).await;
    gateway_task.abort();
    let removed = fs::remove_file(path);
    #[cfg(windows)]
    if let Some(t) = tray {
        t.stop()?;
    }
    if let Frontend::Desktop { close, .. } = &control.ui {
        close(root)?;
    }
    removed?;
    served?;
    Ok(match &control.ui {
        Frontend::Flutter(path) if host.restarting() => Some(path.read().unwrap().clone()),
        _ => None,
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::Duration;
    use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, RegOverridePredefKey};
    use winreg::RegKey;
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    struct Sandbox(RegKey, String);
    impl Sandbox {
        fn new() -> Self {
            let key = format!(r"Software\dsh-host-test-{}", std::process::id());
            let user = RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
            let (test, created) = user.create_subkey(&key).unwrap();
            assert_eq!(created, winreg::enums::REG_CREATED_NEW_KEY);
            unsafe {
                RegOverridePredefKey(HKEY_CURRENT_USER, Some(HKEY(test.raw_handle())))
                    .ok()
                    .unwrap();
            }
            Self(test, key)
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            unsafe {
                RegOverridePredefKey(HKEY_CURRENT_USER, None).ok().unwrap();
            }
            let user = RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
            for key in Path::new(RUN)
                .ancestors()
                .filter(|p| !p.as_os_str().is_empty())
            {
                if self.0.open_subkey(key).is_ok() {
                    self.0.delete_subkey(key).unwrap();
                }
            }
            user.delete_subkey(&self.1).unwrap();
        }
    }
    #[tokio::test]
    async fn registry_and_busy_restart() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::simulation(dir.path()).unwrap();
        let key = hub
            .execute(
                &json!({"op":"open","backend":"mock","target":{"kind":"create","cwd":dir.path()}}),
            )
            .await
            .unwrap()["key"]
            .clone();
        hub.execute(
            &json!({"op":"submit","key":key,"input":{"clientMessageId":"busy","text":"!hang"}}),
        )
        .await
        .unwrap();
        let control = Arc::new(Control {
            root: dir.path().into(),
            ui: Frontend::Flutter(dir.path().join("DSH Go.exe").into()),
            tray: false,
            id: "test".into(),
        });
        let service = HostHttpService::new(hub.clone(), "fixture".into())
            .unwrap()
            .with_control(control.clone());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut server = tokio::spawn(async move { service.serve(listener).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let post = async |body: Value| {
            client
                .post(format!("http://{addr}/dsh-go/v1/host"))
                .bearer_auth("fixture")
                .json(&body)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };
        let registry = Sandbox::new();
        let on = post(json!({"action":"autostart","on":true})).await;
        assert_eq!(on["autostart"]["on"], true);
        let cmd: String = registry
            .0
            .open_subkey(RUN)
            .unwrap()
            .get_value("dsh-go-agents")
            .unwrap();
        assert_eq!(
            cmd,
            format!(
                r#""{}" daemon --tray --data "{}" --launch-ui "{}""#,
                env::current_exe().unwrap().display(),
                dir.path().display(),
                dir.path().join("DSH Go.exe").display()
            )
        );
        let moved = dir.path().join("moved UI.exe");
        let stale = dir.path().join("previous host.exe");
        dsh_os::autostart::set_host(&stale, dir.path(), &moved, true).expect("fixture login item");
        assert_eq!(
            control.status(false).expect("query")["autostart"]["on"],
            false
        );
        control.register_ui(&moved).expect("refresh login item");
        assert_eq!(
            control.status(false).expect("query")["autostart"]["on"],
            true
        );
        assert_eq!(
            post(json!({"autostart":false})).await["autostart"]["on"],
            false
        );
        control.register_ui(&moved).expect("disabled stays off");
        assert!(!dsh_os::autostart::enabled().expect("query"));
        drop(registry);
        let pending = post(json!({"action":"restart-idle"})).await;
        assert_eq!(pending["activeSessions"], 1);
        assert_eq!(pending["restarting"], true);
        assert!(
            tokio::time::timeout(Duration::from_millis(1150), &mut server)
                .await
                .is_err()
        );
        hub.close(key.as_str().unwrap()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
