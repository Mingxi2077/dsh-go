use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
};
use winreg::{RegKey, enums::*};
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "dsh-go-agents";
const RUNNER: &str = "DSHGo";
fn command(exe: &Path) -> OsString {
    let mut s = OsString::from("\"");
    s.push(exe);
    s.push("\" --daemon");
    s
}
fn read(key: &RegKey, name: &str) -> io::Result<Option<OsString>> {
    match key.get_value(name) {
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
        Ok(k) => Ok(read(&k, NAME)?.is_some_and(|s| !s.is_empty())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
pub fn set(executable: &Path, on: bool) -> io::Result<()> {
    set_command(&command(executable), on)
}
pub fn set_host(exe: &Path, root: &Path, ui: &Path, on: bool) -> io::Result<()> {
    let expected = host_command(exe, root, ui);
    if !on {
        return set_command(&expected, false);
    }
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey_with_flags(RUN, KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    if let Some(line) = read(&key, NAME)?
        && !line.is_empty()
        && !owns_host(&line, exe, root, ui)
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "dsh-go-agents autostart belongs to another installation or data directory",
        ));
    }
    key.set_value(NAME, &expected)
}
// A renamed host may refresh only its own directory, UI and data root.
fn owns_host(line: &OsStr, exe: &Path, root: &Path, ui: &Path) -> bool {
    let Some((program, _)) = line
        .to_str()
        .and_then(|s| s.strip_prefix('"'))
        .and_then(|s| s.split_once('"'))
    else {
        return false;
    };
    let program = Path::new(program);
    program
        .parent()
        .zip(exe.parent())
        .is_some_and(|(a, b)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str()))
        && line.eq_ignore_ascii_case(host_command(program, root, ui))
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
    Ok(read(&key, NAME)?
        .is_some_and(|current| current.eq_ignore_ascii_case(host_command(exe, root, ui))))
}
// Accept only the Runner/Setup launch forms, never a path embedded in arguments.
fn runner_path(line: &str) -> Option<&Path> {
    let line = line.trim();
    let (path, args) = if let Some(quoted) = line.strip_prefix('"') {
        quoted.split_once('"')?
    } else {
        line.split_at(line.find(char::is_whitespace).unwrap_or(line.len()))
    };
    if !args.is_empty() && (!args.starts_with(char::is_whitespace) || args.trim() != "--minimized")
    {
        return None;
    }
    Some(Path::new(path))
}

fn owns_runner(exe: &Path, ui: &Path, line: &OsStr) -> bool {
    let Some(dir) = ui.parent() else { return false };
    ui.is_absolute()
        && ui
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("dsh_go.exe"))
        && exe
            .as_os_str()
            .eq_ignore_ascii_case(dir.join(r"data\host\dsh-agent-host.exe").as_os_str())
        && line
            .to_str()
            .and_then(runner_path)
            .is_some_and(|path| path.as_os_str().eq_ignore_ascii_case(ui.as_os_str()))
}

#[derive(Debug, PartialEq)]
enum Migration {
    Keep,
    EnableAndRemove,
    Remove,
}
fn migration(owned: bool, current: Option<&OsStr>, expected: &OsStr) -> Migration {
    if !owned {
        return Migration::Keep;
    }
    match current {
        None => Migration::EnableAndRemove,
        Some(line) if line.is_empty() => Migration::EnableAndRemove,
        Some(line) if line.eq_ignore_ascii_case(expected) => Migration::Remove,
        Some(_) => Migration::Keep,
    }
}

pub fn refresh_host(exe: &Path, root: &Path, ui: &Path) -> io::Result<()> {
    let key = match run(KEY_QUERY_VALUE) {
        Ok(k) => k,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut current = read(&key, NAME)?;
    let expected = host_command(exe, root, ui);
    if let Some(old) = current.as_deref()
        && !old.eq_ignore_ascii_case(&expected)
        && owns_host(old, exe, root, ui)
    {
        set_host(exe, root, ui, true)?;
        current = Some(expected.clone());
    }
    let Some(legacy) = read(&key, RUNNER)? else {
        return Ok(());
    };
    let owned = owns_runner(exe, ui, &legacy);
    match migration(owned, current.as_deref(), &expected) {
        Migration::Keep => return Ok(()),
        // Write first: a failed write must leave the working login item intact.
        Migration::EnableAndRemove => set_host(exe, root, ui, true)?,
        Migration::Remove => (),
    }
    let key = run(KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    if read(&key, RUNNER)?.as_ref() == Some(&legacy) {
        key.delete_value(RUNNER)?;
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
        disable_owned(read(&key, NAME)?.as_deref(), line, || {
            key.delete_value(NAME)
        })
    }
}
fn disable_owned(
    current: Option<&OsStr>,
    expected: &OsStr,
    delete: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if current.is_some_and(|line| line.eq_ignore_ascii_case(expected)) {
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
    if needs_refresh(read(&key, NAME)?.as_deref(), executable) {
        key.set_value(NAME, &command(executable))?;
        return Ok(true);
    }
    Ok(false)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runner_ownership_requires_the_bundled_ui_and_an_exact_command() {
        let host = Path::new(r"C:\App 1\data\host\dsh-agent-host.exe");
        let ui = Path::new(r"C:\App 1\dsh_go.exe");
        let own = r#""c:\APP 1\DSH_GO.EXE" --minimized"#;
        assert!(owns_runner(host, ui, OsStr::new(own)));
        assert!(owns_runner(
            host,
            ui,
            OsStr::new(r#""C:\App 1\dsh_go.exe""#)
        ));
        assert!(!owns_runner(
            host,
            Path::new(r"C:\Other\dsh_go.exe"),
            OsStr::new(own)
        ));
        assert!(!owns_runner(
            Path::new(r"C:\Else\data\host\dsh-agent-host.exe"),
            ui,
            OsStr::new(own)
        ));
        for line in [
            r#""C:\App 10\dsh_go.exe" --minimized"#,
            r#""C:\App 1\dsh_go.exe.bak" --minimized"#,
            r#"cmd /c "C:\App 1\dsh_go.exe" --minimized"#,
            r#""C:\App 1\dsh_go.exe" --data other"#,
            r#""C:\App 1\dsh_go.exe --minimized"#,
            r"C:\App 1\dsh_go.exe --minimized",
            "",
        ] {
            assert!(!owns_runner(host, ui, OsStr::new(line)), "{line}");
        }
        assert_eq!(
            runner_path(r"C:\App\dsh_go.exe --minimized"),
            Some(Path::new(r"C:\App\dsh_go.exe"))
        );
    }

    #[test]
    fn migration_matrix_preserves_off_and_foreign_entries() {
        let own = OsStr::new("owned");
        for (runner, current, expected) in [
            (false, None, Migration::Keep),
            (false, Some(own), Migration::Keep),
            (true, None, Migration::EnableAndRemove),
            (true, Some(OsStr::new("")), Migration::EnableAndRemove),
            (true, Some(own), Migration::Remove),
            (true, Some(OsStr::new("foreign")), Migration::Keep),
        ] {
            assert_eq!(migration(runner, current, own), expected);
        }
    }

    #[test]
    fn host_ownership_allows_only_renames_with_matching_directories_and_ui() {
        let exe = Path::new(r"C:\A\host.exe");
        let root = Path::new(r"C:\A\data");
        let ui = Path::new(r"C:\A\UI.exe");
        let owns = |line: OsString| owns_host(&line, exe, root, ui);
        assert!(owns(host_command(exe, root, ui)));
        assert!(owns(host_command(Path::new(r"c:\a\old.exe"), root, ui)));
        assert!(!owns(host_command(Path::new(r"C:\AB\host.exe"), root, ui)));
        assert!(!owns(host_command(exe, Path::new(r"C:\B\data"), ui)));
        assert!(!owns(host_command(exe, root, Path::new(r"C:\B\UI.exe"))));
        assert!(!owns(command(exe)));
    }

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
