use crate::{
    Reply,
    drivers::{owned, terminate},
    err, uid,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
#[derive(Debug, Clone)]
pub struct InstallId(pub String);

const CODEX: &str = "0.177.4";
const PI: &str = "1.10.0";

pub(crate) fn offered_version(backend: &str) -> Option<&'static str> {
    match backend {
        "codex" => Some(CODEX),
        "claude" => Some("latest"),
        "acp:pi" => Some(PI),
        _ => None,
    }
}

pub async fn install(backend: &str, progress: impl Fn(Value)) -> Reply {
    let packages = match backend {
        "codex" => vec![format!("@openai/codex@{CODEX}")],
        "claude" => vec!["@anthropic-ai/claude-code".into()],
        "acp:pi" => vec![
            format!("@earendil-works/pi-coding-agent@{PI}"),
            "pi-acp@0.0.36".into(),
        ],
        "acp:opencode" => vec!["opencode-ai".into()],
        "acp:qwen" => vec!["@qwen-code/qwen-code".into()],
        "acp:gemini" => vec!["@google/gemini-cli".into()],
        _ => {
            return Err(err(
                "unsupported",
                format!("{backend} has nothing to install"),
            ));
        }
    };
    let mut cmd = Command::new(crate::catalog::resolve_command(if cfg!(windows) {
        "npm.cmd"
    } else {
        "npm"
    }));
    cmd.envs(crate::cli_env::current());
    cmd.args(["install", "-g"]).args(packages);
    run(&mut cmd, Duration::from_secs(300), progress).await
}
pub async fn run(command: &mut Command, deadline: Duration, progress: impl Fn(Value)) -> Reply {
    let id = InstallId(uid());
    let notify = |stage: &str| progress(json!({"stage":stage,"installId":id.0,"manager":"npm"}));
    notify("starting");
    let mut child = owned(command)?;
    let mut lines = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("installer stdout missing"))?,
    )
    .lines();
    let mut tail = std::collections::VecDeque::new();
    let job = async {
        while let Some(line) = lines.next_line().await? {
            progress(json!({"stage":"output","manager":"npm","text":line,"installId":id.0}));
            tail.push_back(line);
            if tail.len() > 40 {
                tail.pop_front();
            }
        }
        child.wait().await
    };
    let ok = match tokio::time::timeout(deadline, job).await {
        Ok(result) => result?.success(),
        Err(_) => {
            terminate(&mut child).await?;
            tail.push_back("Agent installation timed out.".into());
            false
        }
    };
    notify(if ok { "complete" } else { "failed" });
    Ok(json!({"ok":ok,"tail":tail}))
}
