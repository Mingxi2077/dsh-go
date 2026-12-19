use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
};
use winreg::{RegKey, enums::*};
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "dsh-go-agents";
fn command(exe: &Path) -> OsString {
    let mut s = OsString::from("\"");
    s.push(exe);
    s.push("\" --daemon");
    s
}
fn read(key: &RegKey) -> io::Result<Option<OsString>> {
    match key.get_value(NAME) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
fn run(access: u32) -> io::Result<RegKey> {
    RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN, access)
}
pub fn enabled() -> io::Result<bool> {
    match run(KEY_QUERY_VALUE) {
        Ok(k) => Ok(read(&k)?.is_some_and(|s| !s.is_empty())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
pub fn set(executable: &Path, on: bool) -> io::Result<()> {
    set_command(&command(executable), on)
}
pub fn set_host(exe: &Path, root: &Path, ui: &Path, on: bool) -> io::Result<()> {
    set_command(&host_command(exe, root, ui), on)
}
fn host_command(exe: &Path, root: &Path, ui: &Path) -> OsString {
    let mut line = OsString::from("\"");
    line.push(exe);
    line.push("\" daemon --tray --data \"");
    line.push(root);
    line.push("\" --launch-ui \"");
    line.push(ui);
    line.push("\"");
    line
}
pub fn host_enabled(exe: &Path, root: &Path, ui: &Path) -> io::Result<bool> {
    let key = match run(KEY_QUERY_VALUE) {
        Ok(k) => k,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(read(&key)?.is_some_and(|current| current == host_command(exe, root, ui)))
}
pub fn refresh_host(exe: &Path, root: &Path, ui: &Path) -> io::Result<()> {
    let key = match run(KEY_QUERY_VALUE) {
        Ok(k) => k,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(current) = read(&key)? else {
        return Ok(());
    };
    // Do not take over a different data directory or the desktop login item.
    let marker = format!(
        r#"" daemon --tray --data "{}" --launch-ui ""#,
        root.display()
    );
    let line = host_command(exe, root, ui);
    if current != line && current.to_string_lossy().contains(&marker) {
        set_command(&line, true)?;
    }
    Ok(())
}
fn set_command(line: &OsStr, on: bool) -> io::Result<()> {
    if on {
        let (k, _) =
            RegKey::predef(HKEY_CURRENT_USER).create_subkey_with_flags(RUN, KEY_SET_VALUE)?;
        k.set_value(NAME, &line)
    } else {
        let key = match run(KEY_QUERY_VALUE | KEY_SET_VALUE) {
            Ok(key) => key,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        disable_owned(read(&key)?.as_deref(), line, || key.delete_value(NAME))
    }
}
fn disable_owned(
    current: Option<&OsStr>,
    expected: &OsStr,
    delete: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if current == Some(expected) {
        delete()
    } else {
        Ok(())
    }
}
fn needs_refresh(current: Option<&OsStr>, exe: &Path) -> bool {
    current.is_some_and(|s| !s.is_empty() && s != command(exe))
}
pub fn refresh(executable: &Path) -> io::Result<bool> {
    let key = match run(KEY_QUERY_VALUE | KEY_SET_VALUE) {
        Ok(k) => k,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if needs_refresh(read(&key)?.as_deref(), executable) {
        key.set_value(NAME, &command(executable))?;
        return Ok(true);
    }
    Ok(false)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disable_only_deletes_matching_host_command() -> io::Result<()> {
        let exe = Path::new(r"C:\A\host.exe");
        let data = Path::new(r"C:\A\data");
        let ui = Path::new(r"C:\A\UI.exe");
        let own = host_command(exe, data, ui);
        let mut deletes = 0;
        for current in [
            None,
            Some(host_command(Path::new(r"C:\B\host.exe"), data, ui)),
            Some(host_command(exe, Path::new(r"C:\B\data"), ui)),
            Some(host_command(exe, data, Path::new(r"C:\B\UI.exe"))),
            Some(command(exe)),
            Some(own.clone()),
        ] {
            disable_owned(current.as_deref(), &own, || {
                deletes += 1;
                Ok(())
            })?;
            assert_eq!(deletes, usize::from(current.as_ref() == Some(&own)));
        }
        Ok(())
    }
    #[test]
    fn upgrade_respects_off() {
        let p = Path::new(r"C:\应用 程序\dsh.exe");
        assert!(!needs_refresh(None, p));
        assert!(!needs_refresh(Some(OsStr::new("")), p));
        assert!(needs_refresh(Some(OsStr::new("old")), p));
        assert!(!needs_refresh(Some(&command(p)), p));
        assert_eq!(command(p), "\"C:\\应用 程序\\dsh.exe\" --daemon");
    }
}
