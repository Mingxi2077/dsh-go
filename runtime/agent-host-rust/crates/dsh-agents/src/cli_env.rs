use std::collections::BTreeMap;
pub type Environment = BTreeMap<String, String>;

#[cfg(windows)]
fn expand(raw: &str, vars: &Environment) -> String {
    let mut value = raw.to_owned();
    for _ in 0..32 {
        let mut rest = value.as_str();
        let mut out = String::new();
        while let Some((prefix, tail)) = rest.split_once('%')
            && let Some((name, after)) = tail.split_once('%')
        {
            out.push_str(prefix);
            let key = name.to_ascii_uppercase();
            if let Some(replacement) = vars.get(&key) {
                out.push_str(replacement)
            } else {
                out.push_str(&tail[..name.len() + 1]);
                out.insert(out.len() - name.len() - 1, '%');
            }
            rest = after;
        }
        out.push_str(rest);
        if out == value || out.len() > 32767 {
            break;
        }
        value = out;
    }
    value
}
#[cfg(windows)]
fn merge(base: &str, user: &str, machine: &str, aliases: Vec<String>) -> String {
    let mut seen = std::collections::HashSet::new();
    [base, user, machine]
        .into_iter()
        .flat_map(|p| p.split(';'))
        .chain(aliases.iter().map(String::as_str))
        .map(|s| s.trim().trim_matches('"'))
        .filter(|v| !v.is_empty() && seen.insert(v.trim_end_matches('\\').to_lowercase()))
        .collect::<Vec<_>>()
        .join(";")
}
#[cfg(windows)]
pub fn current() -> Environment {
    use std::{env, path::PathBuf};
    use winreg::{
        RegKey,
        enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
    };
    let user = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey("Environment")
        .ok();
    let system = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment")
        .ok();
    let read = |k: &Option<RegKey>, name: &str| k.as_ref()?.get_value::<String, _>(name).ok();
    let mut vars = Environment::new();
    for name in [
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SYSTEMROOT",
        "SYSTEMDRIVE",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "PROGRAMDATA",
        "WINDIR",
        "HOMEDRIVE",
        "HOMEPATH",
        "PNPM_HOME",
        "VOLTA_HOME",
        "BUN_INSTALL",
        "FNM_DIR",
        "NVM_HOME",
        "NVM_SYMLINK",
        "SCOOP",
        "SCOOP_GLOBAL",
        "MISE_DATA_DIR",
        "CARGO_HOME",
        "DENO_INSTALL",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "DSH_HOME",
        "PI_CODING_AGENT_DIR",
        "CLAUDE_CODE_EXECUTABLE",
        "CODEX_EXECUTABLE",
    ] {
        if let Some(value) = env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| read(&user, name))
            .or_else(|| read(&system, name))
        {
            vars.insert(name.into(), value);
        }
    }
    let mut child: Environment = vars
        .iter()
        .filter(|(k, _)| env::var_os(k).is_none())
        .map(|(k, v)| (k.clone(), expand(v, &vars)))
        .collect();
    let aliases = [
        ("FNM_DIR", ""),
        ("APPDATA", "fnm"),
        ("LOCALAPPDATA", "fnm"),
        ("USERPROFILE", ".fnm"),
    ]
    .into_iter()
    .filter_map(|(k, d)| {
        let path = PathBuf::from(expand(vars.get(k)?, &vars))
            .join(d)
            .join("aliases/default");
        path.is_dir().then(|| path.to_string_lossy().into_owned())
    })
    .collect();
    let path = |k| expand(&read(k, "Path").unwrap_or_default(), &vars);
    child.insert(
        "PATH".into(),
        merge(
            &env::var("PATH").unwrap_or_default(),
            &path(&user),
            &path(&system),
            aliases,
        ),
    );
    child
}
#[cfg(not(windows))]
pub fn current() -> Environment {
    Environment::new()
}

#[cfg(all(test, windows))]
#[test]
fn live_path_keeps_process_priority_and_expands_registry() {
    let vars = Environment::from([
        ("ROOT".into(), "X:\\bin".into()),
        ("PKG".into(), "%Root%\\pkg".into()),
    ]);
    assert_eq!(
        merge(
            r"X:\bin",
            &expand(r#""%PKG%";x:\BIN\"#, &vars),
            "Y:\\tools",
            vec![]
        ),
        r"X:\bin;X:\bin\pkg;Y:\tools"
    );
}
