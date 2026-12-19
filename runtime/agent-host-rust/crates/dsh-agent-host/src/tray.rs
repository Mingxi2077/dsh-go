use crate::{
    Result,
    daemon::{Control, Frontend},
};
use dsh_agents::{HostHttpService, server::HostControl};
use dsh_os::{NativeTray, TrayEvent};
use std::{io, path::Path, sync::Arc, thread};
use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT},
};

pub(crate) fn queue_action(host: &HostHttpService, event: TrayEvent) {
    let action = match event {
        TrayEvent::Pair => "pair",
        TrayEvent::CheckUpdate => "check-update",
        TrayEvent::RenderMode => "toggle-render",
        _ => return,
    };
    host.queue_tray_action(action);
}
pub(crate) struct Tray(u32, thread::JoinHandle<Result<()>>);
impl Tray {
    pub fn start(control: Arc<Control>, host: HostHttpService) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let tray = match control.ui {
                Frontend::Desktop { .. } => NativeTray::install()?,
                Frontend::Flutter(_) => {
                    let control = control.clone();
                    let menu = host.clone();
                    NativeTray::install_embedded_with_autostart(move || {
                        control.status(false).map(|s| s["autostart"]["on"] == true)
                    })?
                    .with_menu(move || menu.tray_menu())
                }
            };
            tx.send(unsafe { GetCurrentThreadId() })?;
            loop {
                let result = match tray.next_event() {
                    Ok(
                        event @ (TrayEvent::OpenUi
                        | TrayEvent::HiveStatus
                        | TrayEvent::Pair
                        | TrayEvent::CheckUpdate
                        | TrayEvent::RenderMode),
                    ) => match &control.ui {
                        Frontend::Desktop { open, .. } => open(&control.root),
                        Frontend::Flutter(path) => {
                            queue_action(&host, event);
                            open_flutter(&path.read().expect("path lock poisoned"))
                        }
                    },
                    Ok(TrayEvent::ToggleAutostart) => control
                        .status(false)
                        .and_then(|s| control.autostart(s["autostart"]["on"] != true))
                        .map_err(Into::into),
                    Ok(TrayEvent::ThreadStopped) => return Ok(()),
                    Ok(TrayEvent::Quit) => match host.explicit_stop() {
                        Ok(()) => return Ok(()),
                        Err(e) => Err(e.into()),
                    },
                    Err(e) => {
                        host.shutdown();
                        return Err(e.into());
                    }
                };
                if let Err(e) = result {
                    eprintln!("tray: {e}")
                }
            }
        });
        match rx.recv() {
            Ok(id) => Ok(Self(id, handle)),
            Err(e) => {
                handle
                    .join()
                    .map_err(|_| io::Error::other("tray thread panicked"))??;
                Err(e.into())
            }
        }
    }
    pub fn stop(self) -> Result<()> {
        if !self.1.is_finished() {
            unsafe {
                let _ = PostThreadMessageW(self.0, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        self.1
            .join()
            .map_err(|_| io::Error::other("tray thread panicked"))?
    }
}
fn open_flutter(exe: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use windows::{
        Win32::{Foundation::CloseHandle, System::Threading::*, UI::WindowsAndMessaging::*},
        core::{PWSTR, w},
    };
    let exe = dsh_agents::server::ui_executable(exe)?;
    let mut after = None;
    unsafe {
        while let Ok(hwnd) = FindWindowExW(None, after, w!("FLUTTER_RUNNER_WIN32_WINDOW"), None) {
            after = Some(hwnd);
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut path = vec![0; 32768];
            let mut len = path.len() as u32;
            let query = QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut len,
            );
            CloseHandle(process)?;
            if query.is_ok()
                && String::from_utf16_lossy(&path[..len as usize])
                    .eq_ignore_ascii_case(&exe.to_string_lossy())
            {
                let _ = ShowWindowAsync(
                    hwnd,
                    if IsIconic(hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    },
                );
                let _ = SetForegroundWindow(hwnd);
                return Ok(());
            }
        }
    }
    std::process::Command::new(exe)
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;
    Ok(())
}
