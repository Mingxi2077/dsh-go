use std::{collections::HashMap, io, path::Path, sync::mpsc};
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, w},
};
const RESTORE: usize = 1;
const CALLBACK: u32 = WM_APP + 101;
const CLASS: PCWSTR = w!("dsh-Go.Desktop.Tray");
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    OpenUi,
    HiveStatus,
    Pair,
    CheckUpdate,
    RenderMode,
    ToggleAutostart,
    Quit,
    ThreadStopped,
}
struct State {
    icon: NOTIFYICONDATAW,
    taskbar: u32,
    standalone: bool,
    labels: Box<dyn Fn() -> HashMap<String, String>>,
    autostart: Option<Box<dyn Fn() -> io::Result<bool>>>,
    events: mpsc::Sender<io::Result<TrayEvent>>,
}
/// Install and pump on the same Win32 thread. The window owns no UI engine.
pub struct NativeTray {
    state: Box<State>,
    events: mpsc::Receiver<io::Result<TrayEvent>>,
}
fn icon(path: &Path) -> io::Result<HICON> {
    unsafe {
        if path.try_exists()? {
            return Ok(HICON(
                LoadImageW(
                    None,
                    &HSTRING::from(path.as_os_str()),
                    IMAGE_ICON,
                    0,
                    0,
                    LR_LOADFROMFILE | LR_DEFAULTSIZE,
                )?
                .0,
            ));
        }
        let mut pixels = [0xff2367d1u32; 256];
        for y in 3..13 {
            for x in 4..12 {
                if !(6..=9).contains(&x) || !(5..11).contains(&y) {
                    pixels[16 * y + x] = 0xffffffff;
                }
            }
        }
        Ok(CreateIcon(
            None,
            16,
            16,
            1,
            32,
            [0u8; 32].as_ptr(),
            pixels.as_ptr().cast(),
        )?)
    }
}
fn populate_menu(menu: HMENU, state: &State) -> io::Result<()> {
    unsafe {
        let labels = (state.labels)();
        let label = |key: &str, default: &str| {
            HSTRING::from(
                labels
                    .get(key)
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default),
            )
        };
        AppendMenuW(menu, MF_STRING, 1, &label("open", "打开 DSH Go"))?;
        if state.standalone {
            AppendMenuW(menu, MF_STRING, 5, &label("pair", "配对手机"))?;
            AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
            AppendMenuW(menu, MF_STRING, 6, &label("checkUpdate", "检查更新"))?;
            AppendMenuW(menu, MF_STRING, 7, &label("renderMode", "切换为软件渲染"))?;
        } else {
            AppendMenuW(menu, MF_STRING, 2, w!("蜂巢连接状态"))?;
        }
        let enabled = match &state.autostart {
            Some(check) => check()?,
            None => crate::autostart::enabled()?,
        };
        let flags = if enabled { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, MF_STRING | flags, 3, &label("autostart", "开机自启"))?;
        AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
        AppendMenuW(menu, MF_STRING, 4, &label("quit", "退出"))?;
    }
    Ok(())
}
fn popup(hwnd: HWND, state: &State) -> io::Result<Option<TrayEvent>> {
    unsafe {
        let menu = CreatePopupMenu()?;
        let selected = (|| -> io::Result<_> {
            populate_menu(menu, state)?;
            let mut p = POINT::default();
            GetCursorPos(&mut p)?;
            let _ = SetForegroundWindow(hwnd);
            let id = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                p.x,
                p.y,
                None,
                hwnd,
                None,
            )
            .0;
            PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0))?;
            Ok(match id {
                1 => Some(TrayEvent::OpenUi),
                2 => Some(TrayEvent::HiveStatus),
                3 => Some(TrayEvent::ToggleAutostart),
                4 => Some(TrayEvent::Quit),
                5 => Some(TrayEvent::Pair),
                6 => Some(TrayEvent::CheckUpdate),
                7 => Some(TrayEvent::RenderMode),
                _ => None,
            })
        })();
        DestroyMenu(menu)?;
        selected
    }
}
unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State;
        // The box is pinned by NativeTray until the window is detached on drop.
        if let Some(state) = ptr.as_ref() {
            if msg == state.taskbar || (msg == WM_TIMER && w.0 == RESTORE) {
                if !Shell_NotifyIconW(NIM_ADD, &state.icon).as_bool()
                    && !Shell_NotifyIconW(NIM_MODIFY, &state.icon).as_bool()
                {
                    if SetTimer(Some(hwnd), RESTORE, 1000, None) == 0 {
                        let _ = state.events.send(Err(io::Error::last_os_error()));
                    }
                } else {
                    let _ = KillTimer(Some(hwnd), RESTORE);
                }
                return LRESULT(0);
            }
            let event = match msg {
                CALLBACK => match l.0 as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => Some(TrayEvent::OpenUi),
                    WM_RBUTTONUP | WM_CONTEXTMENU => match popup(hwnd, state) {
                        Ok(event) => event,
                        Err(e) => {
                            eprintln!("tray menu: {e}");
                            None
                        }
                    },
                    _ => None,
                },
                WM_CLOSE => Some(TrayEvent::Quit),
                _ => return DefWindowProcW(hwnd, msg, w, l),
            };
            if let Some(e) = event {
                let _ = state.events.send(Ok(e));
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}
impl NativeTray {
    pub fn install() -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let path = exe
            .parent()
            .ok_or_else(|| std::io::Error::other("missing executable directory"))?
            .join("assets/icons/app_icon.ico");
        if path.try_exists()? {
            Self::install_with_icon(&path)
        } else {
            Self::install_with_icon(Path::new("assets/icons/app_icon.ico"))
        }
    }
    pub fn install_with_icon(path: &Path) -> io::Result<Self> {
        Self::create(Some(path), None)
    }
    pub fn install_embedded() -> io::Result<Self> {
        Self::create(None, None)
    }
    pub fn install_embedded_with_autostart(
        check: impl Fn() -> io::Result<bool> + 'static,
    ) -> io::Result<Self> {
        Self::create(None, Some(Box::new(check)))
    }
    pub fn with_menu(mut self, labels: impl Fn() -> HashMap<String, String> + 'static) -> Self {
        self.state.labels = Box::new(labels);
        self
    }
    fn create(
        path: Option<&Path>,
        autostart: Option<Box<dyn Fn() -> io::Result<bool>>>,
    ) -> io::Result<Self> {
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let taskbar = RegisterWindowMessageW(w!("TaskbarCreated"));
            if taskbar == 0 {
                return Err(io::Error::last_os_error());
            }
            let class = WNDCLASSW {
                hInstance: instance,
                lpszClassName: CLASS,
                lpfnWndProc: Some(procedure),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(io::Error::last_os_error());
            }
            let h = match path {
                Some(path) => icon(path)?,
                None => HICON(
                    LoadImageW(
                        Some(instance),
                        PCWSTR(101 as *const u16),
                        IMAGE_ICON,
                        0,
                        0,
                        LR_DEFAULTSIZE,
                    )?
                    .0,
                ),
            };
            let hwnd = match CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                CLASS,
                w!("dsh-Go"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    DestroyIcon(h)?;
                    return Err(e.into());
                }
            };
            let mut icon = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                hIcon: h,
                uID: 1,
                uCallbackMessage: CALLBACK,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                ..Default::default()
            };
            icon.szTip[..6].copy_from_slice(w!("dsh-Go").as_wide());
            let (tx, rx) = mpsc::channel();
            let tray = Self {
                state: Box::new(State {
                    icon,
                    taskbar,
                    standalone: path.is_none(),
                    labels: Box::new(HashMap::new),
                    autostart,
                    events: tx,
                }),
                events: rx,
            };
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                std::ptr::from_ref(&*tray.state) as isize,
            );
            if !Shell_NotifyIconW(NIM_ADD, &tray.state.icon).as_bool() {
                return Err(io::Error::other("Shell_NotifyIconW(NIM_ADD) failed"));
            }
            Ok(tray)
        }
    }
    pub fn next_event(&self) -> io::Result<TrayEvent> {
        loop {
            if let Ok(event) = self.events.try_recv() {
                return event;
            }
            unsafe {
                let mut msg = MSG::default();
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    -1 => return Err(io::Error::last_os_error()),
                    0 => return Ok(TrayEvent::ThreadStopped),
                    _ => {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
    }
}
impl Drop for NativeTray {
    fn drop(&mut self) {
        unsafe {
            let i = &self.state.icon;
            SetWindowLongPtrW(i.hWnd, GWLP_USERDATA, 0);
            let _ = Shell_NotifyIconW(NIM_DELETE, i);
            let _ = DestroyWindow(i.hWnd);
            let _ = DestroyIcon(i.hIcon);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_autostart_status_uses_host_contract() {
        let (events, _rx) = mpsc::channel();
        let state = State {
            icon: NOTIFYICONDATAW::default(),
            taskbar: 0,
            standalone: true,
            labels: Box::new(HashMap::new),
            autostart: Some(Box::new(|| Ok(false))),
            events,
        };
        assert!(!state.autostart.as_ref().expect("host status")().expect("status"));
    }
    #[test]
    fn embedded_menu_has_six_localized_commands_and_checked_autostart() -> io::Result<()> {
        let (events, _rx) = mpsc::channel();
        let mut state = State {
            icon: NOTIFYICONDATAW::default(),
            taskbar: 0,
            standalone: true,
            labels: Box::new(HashMap::new),
            autostart: Some(Box::new(|| Ok(true))),
            events,
        };
        let read = |state: &State| -> io::Result<Vec<String>> {
            unsafe {
                let menu = CreatePopupMenu()?;
                populate_menu(menu, state)?;
                assert_eq!(GetMenuItemCount(Some(menu)), 8);
                assert_ne!(GetMenuState(menu, 3, MF_BYCOMMAND) & MF_CHECKED.0, 0);
                let names = [1, 5, 6, 7, 3, 4].map(|id| {
                    let mut text = [0u16; 80];
                    let n = GetMenuStringW(menu, id, Some(&mut text), MF_BYCOMMAND);
                    String::from_utf16_lossy(&text[..n as usize])
                });
                DestroyMenu(menu)?;
                Ok(names.into())
            }
        };
        assert_eq!(
            read(&state)?,
            [
                "打开 DSH Go",
                "配对手机",
                "检查更新",
                "切换为软件渲染",
                "开机自启",
                "退出"
            ]
        );
        state.labels = Box::new(|| {
            HashMap::from([
                ("renderMode".into(), "Hardware".into()),
                ("pair".into(), "Pair".into()),
            ])
        });
        assert_eq!(
            read(&state)?,
            [
                "打开 DSH Go",
                "Pair",
                "检查更新",
                "Hardware",
                "开机自启",
                "退出"
            ]
        );
        Ok(())
    }
    #[test]
    fn popup_query_error_keeps_tray_loop_alive() -> io::Result<()> {
        let tray = NativeTray::create(
            Some(Path::new("missing-fixture.ico")),
            Some(Box::new(|| Err(io::Error::other("query failed")))),
        )?;
        let hwnd = tray.state.icon.hWnd;
        unsafe {
            SendMessageW(
                hwnd,
                CALLBACK,
                Some(WPARAM(1)),
                Some(LPARAM(WM_RBUTTONUP as isize)),
            );
            SendMessageW(
                hwnd,
                CALLBACK,
                Some(WPARAM(1)),
                Some(LPARAM(WM_LBUTTONUP as isize)),
            );
        }
        assert_eq!(tray.next_event()?, TrayEvent::OpenUi);
        Ok(())
    }
    #[test]
    fn reattach_and_open() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icons/app_icon.ico");
        assert!(path.is_file());
        drop(NativeTray::install_with_icon(&path).unwrap());
        let tray = NativeTray::install_with_icon(Path::new("missing-fixture.ico")).unwrap();
        unsafe {
            let state = &tray.state;
            let hwnd = state.icon.hWnd;
            assert!(!IsWindowVisible(hwnd).as_bool());
            assert!(Shell_NotifyIconW(NIM_DELETE, &state.icon).as_bool());
            SendMessageW(hwnd, state.taskbar, None, None);
            assert!(Shell_NotifyIconW(NIM_MODIFY, &state.icon).as_bool());
            assert!(Shell_NotifyIconW(NIM_DELETE, &state.icon).as_bool());
            SendMessageW(hwnd, WM_TIMER, Some(WPARAM(RESTORE)), None);
            assert!(Shell_NotifyIconW(NIM_MODIFY, &state.icon).as_bool());
            for msg in [WM_LBUTTONUP, WM_LBUTTONDBLCLK] {
                PostMessageW(Some(hwnd), CALLBACK, WPARAM(1), LPARAM(msg as isize)).unwrap();
                assert_eq!(tray.next_event().unwrap(), TrayEvent::OpenUi);
            }
        }
    }
}
