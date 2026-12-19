use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    sync::mpsc,
    thread,
};
use windows::{
    Win32::{
        Foundation::*,
        NetworkManagement::WindowsFirewall::*,
        System::{
            Com::*,
            Registry::{
                HKEY, REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, RegNotifyChangeKeyValue,
            },
            Threading::{CreateEventW, WaitForSingleObject},
        },
    },
    core::{BSTR, Result},
};

const NAME: &str = "dsh-Go Desktop (Private)";
type Work = Box<dyn FnOnce(&mut Policy) + Send>;
// Item() can traverse the full rule collection. Track changes to the local
// policy rather than polling COM on every refresh of the desktop UI.
struct Policy {
    rules: INetFwRules,
    rule: Option<INetFwRule>,
    key: winreg::RegKey,
    changed: OwnedHandle,
    invalidated: bool,
}
impl Policy {
    fn new(rules: INetFwRules) -> io::Result<Self> {
        use winreg::{
            RegKey,
            enums::{HKEY_LOCAL_MACHINE, KEY_NOTIFY},
        };
        let key = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
            r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy",
            KEY_NOTIFY,
        )?;
        let changed =
            unsafe { OwnedHandle::from_raw_handle(CreateEventW(None, false, false, None)?.0) };
        let mut p = Self {
            rules,
            rule: None,
            key,
            changed,
            invalidated: false,
        };
        p.watch()?;
        p.rule = find(&p.rules)?;
        Ok(p)
    }
    fn watch(&self) -> io::Result<()> {
        unsafe {
            RegNotifyChangeKeyValue(
                HKEY(self.key.raw_handle()),
                true,
                REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_CHANGE_NAME,
                Some(HANDLE(self.changed.as_raw_handle())),
                true,
            )
            .ok()?;
        }
        Ok(())
    }
    fn current(&mut self) -> io::Result<Option<&INetFwRule>> {
        match unsafe { WaitForSingleObject(HANDLE(self.changed.as_raw_handle()), 0) } {
            WAIT_OBJECT_0 => {
                self.invalidated = true;
                self.watch()?;
            }
            WAIT_TIMEOUT => (),
            _ => return Err(io::Error::last_os_error()),
        }
        if self.invalidated {
            self.rule = find(&self.rules)?;
            self.invalidated = false;
        }
        Ok(self.rule.as_ref())
    }
}
pub struct FirewallCom {
    tx: Option<mpsc::Sender<Work>>,
    worker: Option<thread::JoinHandle<()>>,
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
fn policy() -> io::Result<(Apartment, Policy)> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let apartment = Apartment;
        let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
        Ok((apartment, Policy::new(policy.Rules()?)?))
    }
}
fn find(rules: &INetFwRules) -> Result<Option<INetFwRule>> {
    match unsafe { rules.Item(&BSTR::from(NAME)) } {
        Ok(r) => Ok(Some(r)),
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(None),
        Err(e) => Err(e),
    }
}
fn matches(rule: &INetFwRule, app: &str) -> Result<bool> {
    unsafe {
        Ok(rule.Enabled()?.as_bool()
            && rule.Profiles()? == NET_FW_PROFILE2_PRIVATE.0
            && rule.Direction()? == NET_FW_RULE_DIR_IN
            && rule.Action()? == NET_FW_ACTION_ALLOW
            && rule
                .ApplicationName()?
                .to_string()
                .eq_ignore_ascii_case(app))
    }
}
fn new_rule(app: &str) -> Result<INetFwRule> {
    unsafe {
        let r: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        r.SetName(&BSTR::from(NAME))?;
        r.SetProfiles(NET_FW_PROFILE2_PRIVATE.0)?;
        r.SetApplicationName(&BSTR::from(app))?;
        r.SetDirection(NET_FW_RULE_DIR_IN)?;
        r.SetAction(NET_FW_ACTION_ALLOW)?;
        r.SetEnabled(VARIANT_TRUE)?;
        Ok(r)
    }
}
fn program(path: &Path) -> io::Result<String> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected absolute executable path",
        ));
    }
    Ok(path
        .to_str()
        .ok_or(io::ErrorKind::InvalidInput)?
        .replace('/', "\\"))
}
impl FirewallCom {
    pub fn new() -> io::Result<Self> {
        let (worker, ready) = Self::start()?;
        ready.recv().map_err(io::Error::other)??;
        Ok(worker)
    }
    /// Start on the desktop boot path without blocking the UI on the firewall service.
    pub fn start() -> io::Result<(Self, mpsc::Receiver<io::Result<()>>)> {
        let (tx, rx) = mpsc::channel::<Work>();
        let (init, ready) = mpsc::sync_channel(1);
        let worker =
            thread::Builder::new()
                .name("dsh-firewall".into())
                .spawn(move || match policy() {
                    Ok((_apartment, mut rules)) => {
                        let _ = init.send(Ok(()));
                        for job in rx {
                            job(&mut rules);
                        }
                        drop(rules);
                    }
                    Err(e) => {
                        let _ = init.send(Err(e));
                    }
                })?;
        Ok((
            Self {
                tx: Some(tx),
                worker: Some(worker),
            },
            ready,
        ))
    }
    fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Policy) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .as_ref()
            .ok_or_else(|| io::Error::other("firewall worker stopped"))?
            .send(Box::new(move |r| {
                let _ = tx.send(job(r));
            }))
            .map_err(|_| io::Error::other("firewall worker stopped"))?;
        rx.recv().map_err(io::Error::other)?
    }
    /// Flutter and Windows can create several differently named rules for one program.
    pub fn inbound_state(&self, exe: &Path) -> io::Result<&'static str> {
        use windows::{
            Win32::System::{
                Ole::IEnumVARIANT,
                Variant::{VARIANT, VT_DISPATCH},
            },
            core::Interface,
        };
        let app = program(exe)?;
        self.run(move |policy| unsafe {
            let rules: IEnumVARIANT = policy.rules._NewEnum()?.cast()?;
            let mut state = "missing";
            loop {
                let mut entry = VARIANT::default();
                let mut count = 0;
                rules
                    .Next(std::slice::from_mut(&mut entry), &mut count)
                    .ok()?;
                if count == 0 {
                    return Ok(state);
                }
                let value = &entry.Anonymous.Anonymous;
                if value.vt != VT_DISPATCH {
                    return Err(io::Error::other("expected firewall rule"));
                }
                let rule: INetFwRule = value
                    .Anonymous
                    .pdispVal
                    .as_ref()
                    .ok_or_else(|| io::Error::other("empty firewall rule"))?
                    .cast()?;
                if !rule
                    .ApplicationName()?
                    .to_string()
                    .eq_ignore_ascii_case(&app)
                    || !rule.Enabled()?.as_bool()
                    || rule.Direction()? != NET_FW_RULE_DIR_IN
                    || rule.Profiles()? & NET_FW_PROFILE2_PRIVATE.0 == 0
                {
                    continue;
                }
                match rule.Action()? {
                    NET_FW_ACTION_BLOCK => return Ok("blocked"),
                    NET_FW_ACTION_ALLOW => state = "allowed",
                    _ => (),
                }
            }
        })
    }
    /// Queries the rule managed by this host, not unrelated administrator policies.
    pub fn allows_inbound(&self, exe: &Path) -> io::Result<bool> {
        let app = program(exe)?;
        self.run(move |rules| match rules.current()? {
            Some(r) => Ok(matches(r, &app)?),
            None => Ok(false),
        })
    }
    pub fn set_inbound(&self, exe: &Path, allow: bool) -> io::Result<()> {
        let app = program(exe)?;
        self.run(move |rules| unsafe {
            if let Some(r) = rules.current()? {
                if allow && matches(r, &app)? {
                    return Ok(());
                }
                if !allow {
                    if r.ApplicationName()?.to_string().eq_ignore_ascii_case(&app) {
                        rules.rules.Remove(&BSTR::from(NAME))?;
                        rules.rule = None;
                    }
                    return Ok(());
                }
            }
            // Add replaces the same named rule; never enable a partly configured rule.
            if allow {
                let rule = new_rule(&app)?;
                rules.rules.Add(&rule)?;
                rules.rule = Some(rule);
            }
            Ok(())
        })
    }
}
impl Drop for FirewallCom {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_rule_and_query() {
        let app = std::env::current_exe().unwrap();
        let t = std::time::Instant::now();
        let (fw, ready) = FirewallCom::start().unwrap();
        println!("COM start: {:?}", t.elapsed());
        ready.recv().unwrap().unwrap();
        println!("COM setup: {:?}", t.elapsed());
        assert!(matches!(
            fw.inbound_state(&app).unwrap(),
            "allowed" | "blocked" | "missing"
        ));
        let name = program(&app).unwrap();
        fw.run(move |_| {
            let r = new_rule(&name)?;
            assert!(matches(&r, &name)?);
            assert_eq!(unsafe { r.Profiles()? } & NET_FW_PROFILE2_PUBLIC.0, 0);
            Ok(())
        })
        .unwrap();
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let allowed = fw.allows_inbound(&app).unwrap();
            println!("COM query: {:?}, allowed={allowed}", t.elapsed());
        }
    }
}
