use crate::{now, s};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path, time::Duration};

#[cfg(windows)]
fn registered() -> Vec<String> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Lxss")
    else {
        return vec![];
    };
    key.enum_keys()
        .flatten()
        .filter_map(|k| {
            key.open_subkey(k)
                .ok()?
                .get_value::<String, _>("DistributionName")
                .ok()
        })
        .filter(|n| valid(n))
        .collect()
}
#[cfg(not(windows))]
fn registered() -> Vec<String> {
    vec![]
}
fn valid(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "" | "docker-desktop" | "docker-desktop-data"
    )
}
fn decode(bytes: &[u8]) -> String {
    let text = if bytes.starts_with(&[255, 254]) || bytes.contains(&0) {
        String::from_utf16_lossy(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect::<Vec<_>>(),
        )
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    text.trim_start_matches('\u{feff}').replace('\0', "")
}
async fn wsl(args: &[&str], seconds: u64) -> Option<String> {
    let exe = std::env::var_os("SystemRoot").map(|d| Path::new(&d).join("System32/wsl.exe"))?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args);
    let result = tokio::time::timeout(
        Duration::from_secs(seconds),
        crate::drivers::output(&mut cmd),
    )
    .await
    .ok()?
    .ok()?;
    result.status.success().then(|| decode(&result.stdout))
}
const SCRIPT: &str = r#"
PATH="$PATH:$HOME/.local/bin:$HOME/.npm-global/bin:$HOME/.volta/bin:$HOME/.bun/bin:$HOME/.local/share/pnpm:$HOME/.cargo/bin"
for dir in "$HOME"/.nvm/versions/node/*/bin "$HOME"/.local/share/fnm/node-versions/*/installation/bin; do [ ! -d "$dir" ] || PATH="$PATH:$dir"; done
printf 'BEGIN:%s\n' "$1"
for name in claude codex opencode gemini qwen pi-acp agy dsh; do
  p=$(command -v "$name") || continue
  real=$(readlink -f "$p") || continue
  case "$real:$p" in /mnt/[a-zA-Z]/*|*:/mnt/[a-zA-Z]/*) continue;; esac
  awk -v f="$real" -v p="$p" '($3=="drvfs" || $3=="9p") && (index(f,$2"/")==1 || index(p,$2"/")==1){exit 1}' /proc/mounts || continue
  ver=$(timeout 3 "$p" --version 2>/dev/null | head -n 1 | tr -d '\r\t')
  printf '%s\t%s\t%s\n' "$name" "$p" "$ver"
done
printf 'END:%s\n' "$1"
"#;
fn source(path: &str) -> &'static str {
    for (dir, source) in [
        ("/.nvm/", "nvm"),
        ("/.fnm/", "fnm"),
        ("/fnm/", "fnm"),
        ("/.volta/", "volta"),
        ("/.bun/", "bun"),
        ("/pnpm/", "pnpm"),
        ("/.npm-global/", "npm"),
        ("/.npm/", "npm"),
        ("/.yarn/", "yarn"),
        ("/mise/", "mise"),
        ("/.asdf/", "asdf"),
        ("/.cargo/", "cargo"),
        ("/.deno/", "deno"),
        ("/linuxbrew/", "homebrew"),
        ("/homebrew/", "homebrew"),
        ("/.local/bin/", "local-bin"),
    ] {
        if path.contains(dir) {
            return source;
        }
    }
    if ["/usr/local/bin/", "/usr/bin/", "/bin/"]
        .iter()
        .any(|d| path.starts_with(d))
    {
        "path"
    } else {
        "other"
    }
}
fn parse(text: &str, marker: &str) -> Option<Value> {
    let (_, frame) = text.split_once(&format!("BEGIN:{marker}\n"))?;
    let (frame, _) = frame.split_once(&format!("END:{marker}"))?;
    let mut clis = vec![];
    for line in frame.lines() {
        let mut fields = line.split('\t');
        let (Some(cmd), Some(path)) = (fields.next(), fields.next()) else {
            continue;
        };
        if !path.starts_with('/')
            || path
                .strip_prefix("/mnt/")
                .is_some_and(|t| t.split('/').next().is_some_and(|v| v.len() == 1))
        {
            continue;
        }
        let id = match cmd {
            "codex" | "claude" => cmd.to_owned(),
            "pi-acp" => "acp:pi".into(),
            "opencode" | "gemini" | "qwen" | "agy" | "dsh" => format!("acp:{cmd}"),
            _ => continue,
        };
        let mut cli =
            json!({"backendId":id,"command":cmd,"executablePath":path,"source":source(path)});
        if let Some(v) = fields.next().and_then(|line| {
            line.split(|c: char| !c.is_ascii_digit() && c != '.')
                .find(|t| t.contains('.') && t.starts_with(|c: char| c.is_ascii_digit()))
        }) {
            cli["version"] = v.into()
        }
        clis.push(cli)
    }
    Some(clis.into())
}
#[derive(Default)]
pub struct Scanner {
    running: std::sync::Mutex<(u64, BTreeSet<String>)>,
    full: tokio::sync::Mutex<()>,
}
impl Scanner {
    pub async fn scan(&self, root: &Path, enabled: bool, fast: bool, refresh: bool) -> Value {
        let names = registered();
        if !enabled || names.is_empty() {
            return json!({"available":!names.is_empty(),"enabled":enabled,"distros":[]});
        }
        let _full = (!fast).then(|| self.full.try_lock().ok()).flatten();
        let file = root.join("wsl-scan-cache.json");
        let mut disk = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(|v| v["version"] == 1 && v["distros"].is_object())
            .unwrap_or_else(|| json!({"version":1,"distros":{}}));
        let (until, mut running) = self.running.lock().expect("running distros").clone();
        if _full.is_some() && (refresh || until <= now()) {
            let output = wsl(&["-l", "--running", "-q"], 5).await;
            let ttl = if output.is_some() { 3000 } else { 30000 };
            running = output
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|n| valid(n))
                .map(str::to_lowercase)
                .collect();
            *self.running.lock().expect("running distros") = (now() + ttl, running.clone());
        }
        let mut pending = tokio::task::JoinSet::new();
        let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(3));
        for name in &names {
            if _full.is_none()
                || !running.contains(&name.to_lowercase())
                || !refresh
                    && disk["distros"][name]["probedAt"]
                        .as_u64()
                        .is_some_and(|t| now().saturating_sub(t) < 30000)
            {
                continue;
            }
            let name = name.clone();
            let limit = limit.clone();
            pending.spawn(async move {
                let _permit = limit.acquire().await.ok()?;
                let marker = crate::uid();
                let output = wsl(
                    &["-d", &name, "--exec", "sh", "-lc", SCRIPT, "scan", &marker],
                    12,
                )
                .await?;
                Some((name, parse(&output, &marker)?))
            });
        }
        let mut dirty = false;
        let end = tokio::time::Instant::now() + Duration::from_secs(12);
        while let Ok(Some(result)) = tokio::time::timeout_at(end, pending.join_next()).await {
            if let Ok(Some((name, clis))) = result {
                disk["distros"][name] = json!({"probedAt":now(),"clis":clis});
                dirty = true;
            }
        }
        if dirty && let Err(e) = crate::files::save(&file, disk.to_string().as_bytes()) {
            eprintln!("WSL cache: {e}")
        }
        snapshot(&names, &running, &disk)
    }
}
fn snapshot(names: &[String], running: &BTreeSet<String>, disk: &Value) -> Value {
    let distros:Vec<_>=names.iter().map(|name|{
        let saved=&disk["distros"][name];
        json!({"name":name,"state":if running.contains(&name.to_lowercase()){"running"}else{"asleep"},"probedAt":saved["probedAt"],"clis":saved["clis"].as_array().cloned().unwrap_or_default()})
    }).collect();
    json!({"available":true,"enabled":true,"distros":distros})
}
pub fn enrich(rows: &mut [Value], snapshot: &Value) {
    for distro in snapshot["distros"].as_array().into_iter().flatten() {
        for cli in distro["clis"].as_array().into_iter().flatten() {
            let Some(row) = rows.iter_mut().find(|v| v["id"] == s(cli, "backendId")) else {
                continue;
            };
            let mut item = json!({"distro":distro["name"],"state":distro["state"],"executablePath":cli["executablePath"],"source":cli["source"]});
            if let Some(v) = cli.get("version") {
                item["version"] = v.clone()
            }
            if row["wslMatches"].is_null() {
                row["wslMatches"] = json!([])
            }
            if let Some(items) = row["wslMatches"].as_array_mut() {
                items.push(item)
            }
        }
    }
}
#[test]
fn utf16_mount_filter_and_sleeping_cache() {
    let bytes: Vec<_> = "\u{feff}Ubuntu\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(decode(&bytes), "Ubuntu\r\n");
    assert!(!valid("Docker-Desktop-Data"));
    let clis=parse("noise\nBEGIN:x\ncodex\t/home/u/.nvm/bin/codex\tv2.1.2\nclaude\t/mnt/c/bin/claude\t1.2.3\nEND:x","x").unwrap();
    assert_eq!(clis.as_array().unwrap().len(), 1);
    let snap = snapshot(
        &["Ubuntu".into()],
        &BTreeSet::new(),
        &json!({"distros":{"Ubuntu":{"clis":clis,"probedAt":123}}}),
    );
    let mut rows = [json!({"id":"codex"})];
    enrich(&mut rows, &snap);
    assert_eq!(
        rows[0]["wslMatches"][0],
        json!({"distro":"Ubuntu","state":"asleep","version":"2.1.2","source":"nvm","executablePath":"/home/u/.nvm/bin/codex"})
    );
}
