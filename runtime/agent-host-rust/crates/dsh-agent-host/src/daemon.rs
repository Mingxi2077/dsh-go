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
    id: String,
}
impl HostControl for Control {
    fn status(&self, ping: bool) -> io::Result<Value> {
        let mut v = json!({"installed":true,"hostId":self.id});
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
            Frontend::Flutter(path) => dsh_os::autostart::set_host(
                &exe,
                &self.root,
                &path.read().expect("path lock poisoned"),
                on,
            ),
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
#[cfg(windows)]
fn init_tray(
    host: HostHttpService,
    start: impl FnOnce(HostHttpService) -> Result<crate::tray::Tray>,
) -> (HostHttpService, Option<crate::tray::Tray>) {
    match start(host.clone()) {
        Ok(tray) => (host.with_tray(true), Some(tray)),
        Err(e) => {
            eprintln!("tray unavailable, continuing without tray: {e}");
            (host.with_tray(false), None)
        }
    }
}

pub async fn run(
    root: &Path,
    guard: &InstanceGuard,
    port: u16,
    tray: bool,
    ui: Frontend,
) -> Result<Option<(PathBuf, Option<dsh_os::ManagedChild>)>> {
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
    let (host, tray) = if tray {
        init_tray(host, |service| {
            crate::tray::Tray::start(control.clone(), service)
        })
    } else {
        (host, None)
    };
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
        program: Some(dunce::canonicalize(std::env::current_exe()?)?),
        executable: Some(dunce::canonicalize(std::env::current_exe()?)?),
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
    let web = host.finish_web().await?;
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
        Frontend::Flutter(path) if host.restarting() => Some((
            path.read()
                .map_err(|_| io::Error::other("UI path lock poisoned"))?
                .clone(),
            web,
        )),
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
    struct Sandbox(RegKey);
    impl Sandbox {
        fn new(dir: &Path) -> Self {
            // Keep even the test root out of the real user hive.
            let test = RegKey::load_app_key(dir.join("run.dat"), true).unwrap();
            unsafe {
                RegOverridePredefKey(HKEY_CURRENT_USER, Some(HKEY(test.raw_handle())))
                    .ok()
                    .unwrap();
            }
            Self(test)
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            unsafe {
                RegOverridePredefKey(HKEY_CURRENT_USER, None).ok().unwrap();
            }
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
        let registry = Sandbox::new(dir.path());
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
        post(json!({"action":"autostart","on":false})).await;
        let moved = dir.path().join("moved UI.exe");
        let stale = env::current_exe()
            .unwrap()
            .with_file_name("previous host.exe");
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
        let binary = dir.path().join(r"data\host\dsh-agent-host.exe");
        let ui = dir.path().join("dsh_go.exe");
        let run = registry
            .0
            .open_subkey_with_flags(RUN, winreg::enums::KEY_ALL_ACCESS)
            .unwrap();
        let old = format!(r#""{}" --minimized"#, ui.display());
        let foreign = dir.path().join(r"other\data\host\dsh-agent-host.exe");
        let other_data = dir.path().join("other-data");
        run.set_value("DSHGo", &old).unwrap();
        for (exe, data) in [(&foreign, dir.path()), (&binary, other_data.as_path())] {
            dsh_os::autostart::set_host(exe, data, &ui, true).unwrap();
            let conflict = control.autostart(true).unwrap_err();
            assert_eq!(conflict.kind(), io::ErrorKind::AlreadyExists);
            assert!(conflict.to_string().contains("dsh-go-agents"));
            dsh_os::autostart::refresh_host(&binary, dir.path(), &ui).unwrap();
            assert!(dsh_os::autostart::host_enabled(exe, data, &ui).unwrap());
            assert_eq!(run.get_value::<String, _>("DSHGo").unwrap(), old);
            dsh_os::autostart::set_host(exe, data, &ui, false).unwrap();
        }
        for _ in 0..2 {
            run.set_value("DSHGo", &old).unwrap();
            dsh_os::autostart::refresh_host(&binary, dir.path(), &ui).unwrap();
            assert!(dsh_os::autostart::host_enabled(&binary, dir.path(), &ui).unwrap());
            assert_eq!(
                run.get_value::<String, _>("DSHGo").unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        dsh_os::autostart::set_host(&binary, dir.path(), &ui, false).unwrap();
        dsh_os::autostart::refresh_host(&binary, dir.path(), &ui).unwrap();
        assert!(!dsh_os::autostart::enabled().unwrap());
        drop(run);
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

#[cfg(all(test, windows))]
mod tray_tests {
    use super::*;
    use dsh_os::TrayEvent;
    struct Ui;
    impl HostControl for Ui {
        fn status(&self, _: bool) -> io::Result<Value> {
            Ok(json!({"installed":true}))
        }
        fn register_ui(&self, _: &Path) -> io::Result<()> {
            Ok(())
        }
        fn autostart(&self, _: bool) -> io::Result<()> {
            unreachable!()
        }
    }
    #[tokio::test]
    async fn tray_add_failure_serves_headless() -> Result<()> {
        let root = tempfile::tempdir()?;
        let service = HostHttpService::new(Hub::simulation(root.path())?, "fixture".into())?
            .with_control(Arc::new(Ui));
        let (host, tray) = init_tray(service, |_| {
            Err(io::Error::other("Shell_NotifyIconW(NIM_ADD) failed").into())
        });
        assert!(tray.is_none());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let service = host.clone();
        let server = tokio::spawn(async move { service.serve(listener).await });
        let client = reqwest::Client::builder().no_proxy().build()?;
        for path in ["/dsh-go/v1/host", "/dsh-go/v1/host?ping=1", "/ping"] {
            let response = client
                .get(format!("{url}{path}"))
                .bearer_auth("fixture")
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(response["trayOwned"], false);
        }
        host.shutdown();
        server.await??;
        Ok(())
    }
    #[tokio::test]
    async fn tray_menu_updates_and_actions_are_consumed_once() -> Result<()> {
        let root = tempfile::tempdir()?;
        let host = HostHttpService::new(Hub::simulation(root.path())?, "fixture".into())?
            .with_control(Arc::new(Ui))
            .with_tray(true);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let service = host.clone();
        let server = tokio::spawn(async move { service.serve(listener).await });
        let client = reqwest::Client::builder().no_proxy().build()?;
        let post = async |body: Value| {
            client
                .post(format!("{url}/dsh-go/v1/host"))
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
        let exe = env::current_exe()?;
        let register = json!({"action":"register-ui","exe":exe,"trayMenu":{"open":"Open","renderMode":"Software"}});
        assert_eq!(
            post(register.clone()).await.get("pendingTrayAction"),
            Some(&Value::Null)
        );
        let status = post(json!({"action":"ui-exiting","pid":12345})).await;
        assert_eq!(status["trayOwned"], true);
        assert_eq!(status["pid"], std::process::id());
        assert!(!host.can_wake_ui(12345));
        assert!(host.can_wake_ui(67890));
        post(json!({"action":"register-ui","exe":exe,"pid":12345})).await;
        assert!(!host.can_wake_ui(12345));
        post(json!({"action":"register-ui","exe":exe,"pid":67890})).await;
        assert!(host.can_wake_ui(12345));
        post(json!({"action":"ui-exiting"})).await;
        post(json!({"action":"ui-exiting","pid":67890})).await;
        post(register.clone()).await;
        assert!(host.can_wake_ui(67890));
        post(json!({"action":"tray-menu","trayMenu":{"renderMode":"Hardware","quit":"Exit"}}))
            .await;
        assert_eq!(host.tray_menu()["open"], "Open");
        assert_eq!(host.tray_menu()["renderMode"], "Hardware");
        let take = json!({"action":"take-tray-action"});
        for (event, action) in [
            (TrayEvent::Pair, "pair"),
            (TrayEvent::CheckUpdate, "check-update"),
            (TrayEvent::RenderMode, "toggle-render"),
        ] {
            crate::tray::queue_action(&host, event);
            assert_eq!(post(register.clone()).await["pendingTrayAction"], action);
            assert_eq!(post(take.clone()).await, json!({"action":null}));
            crate::tray::queue_action(&host, event);
            let (a, b) = tokio::join!(post(take.clone()), post(take.clone()));
            assert!(
                (a["action"] == action && b["action"].is_null())
                    || (b["action"] == action && a["action"].is_null())
            );
        }
        crate::tray::queue_action(&host, TrayEvent::Pair);
        crate::tray::queue_action(&host, TrayEvent::RenderMode);
        assert_eq!(
            post(json!({"action":"register-ui","executable":exe})).await["pendingTrayAction"],
            "toggle-render"
        );
        assert_eq!(post(take).await, json!({"action":null}));
        host.explicit_stop()?;
        assert!(root.path().join("stopped.json").is_file());
        assert!(!host.restarting());
        server.await??;
        Ok(())
    }
}
