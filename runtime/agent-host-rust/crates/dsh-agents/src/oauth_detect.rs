use crate::cli_env::Environment;
use std::path::{Path, PathBuf};

// OAuth status uses file metadata only; credential contents stay unread.
fn populated(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}
fn providers(path: &Path) -> bool {
    populated(path)
}
pub fn detect(
    id: &str,
    root: &Path,
    vars: &Environment,
    agy: Option<&'static str>,
) -> &'static str {
    let Some(home) = std::env::home_dir() else {
        return "unknown";
    };
    if id == "claude" && std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
        return "ok";
    }
    local(id, &home, root, agy, |k| {
        vars.get(k).cloned().or_else(|| std::env::var(k).ok())
    })
}
fn local(
    id: &str,
    home: &Path,
    root: &Path,
    agy: Option<&'static str>,
    get: impl Fn(&str) -> Option<String>,
) -> &'static str {
    let dir = |k: &str, default: &str| -> PathBuf {
        let Some(v) = get(k).filter(|v| !v.trim().is_empty()) else {
            return home.join(default);
        };
        let v = v.trim();
        if v == "~" {
            home.into()
        } else if let Some(rest) = v.strip_prefix("~/") {
            home.join(rest)
        } else {
            v.into()
        }
    };
    let present = match id {
        "claude" => {
            let found = populated(&dir("CLAUDE_CONFIG_DIR", ".claude").join(".credentials.json"));
            if !found && cfg!(target_os = "macos") {
                return "unknown";
            }
            found
        }
        "codex" => {
            let dir = dir("CODEX_HOME", ".codex");
            if populated(&dir.join("auth.json")) {
                return "ok";
            }
            if dir.join("config.toml").is_file() {
                return "unknown";
            }
            false
        }
        "acp:agy" => return agy.unwrap_or("unknown"),
        "acp:gemini" => populated(&home.join(".gemini/oauth_creds.json")),
        "acp:qwen" => populated(&home.join(".qwen/oauth_creds.json")),
        "acp:pi" => {
            providers(&dir("PI_CODING_AGENT_DIR", ".pi/agent").join("auth.json"))
                || providers(&root.join("backends/acp-pi/oauth-backup.json"))
        }
        "acp:opencode" => {
            providers(&dir("XDG_DATA_HOME", ".local/share").join("opencode/auth.json"))
                || get("LOCALAPPDATA")
                    .is_some_and(|p| providers(&Path::new(&p).join("opencode/auth.json")))
        }
        _ => return "unknown",
    };
    if present { "ok" } else { "missing" }
}
#[test]
fn oauth_file_keyring_and_provider_status() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let status = |id| local(id, home, home, None, |_| None);
    assert_eq!(status("codex"), "missing");
    std::fs::create_dir(home.join(".codex"))?;
    std::fs::write(
        home.join(".codex/config.toml"),
        "cli_auth_credentials_store = 'keyring'",
    )?;
    assert_eq!(status("codex"), "unknown");
    std::fs::write(home.join(".codex/auth.json"), r#"{"account":{}}"#)?;
    assert_eq!(status("codex"), "ok");
    std::fs::create_dir_all(home.join(".pi/agent"))?;
    std::fs::write(
        home.join(".pi/agent/auth.json"),
        r#"{"demo":{"type":"oauth"}}"#,
    )?;
    assert_eq!(status("acp:pi"), "ok");
    assert_eq!(status("other"), "unknown");
    Ok(())
}
