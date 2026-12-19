use crate::{Reply, bad, drivers::terminate, err, s, uid};
use serde_json::{Value, json};
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Mutex, mpsc, watch},
};
struct Job {
    id: String,
    state: watch::Receiver<Value>,
    input: mpsc::UnboundedSender<Option<String>>,
}
#[derive(Default)]
pub struct Login(Mutex<HashMap<String, Job>>);
type Flow = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    Value,
);
fn flow(b: &str) -> Result<Flow, crate::ChannelError> {
    Ok(match b {
        "codex" => (
            "codex",
            &["login", "--device-auth"],
            &["login", "status"],
            json!({"backend":b,"method":"device-code","command":"codex login --device-auth","login":true}),
        ),
        "claude" => (
            "claude",
            &["auth", "login"],
            &["auth", "status"],
            json!({"backend":b,"method":"paste-code","command":"claude auth login","login":true}),
        ),
        "acp:agy" => (
            "agy",
            &["login", "--no-browser"],
            &["login", "--status"],
            json!({"backend":b,"method":"paste-code","command":"agy acp --login","login":true}),
        ),
        "acp:pi" => (
            "pi",
            &["auth", "login"],
            &["auth", "status"],
            json!({"backend":b,"method":"providers","command":"pi auth login","login":true}),
        ),
        _ => return Err(err("unsupported", "this backend has no host login")),
    })
}
async fn lines(input: impl AsyncRead + Unpin, tx: mpsc::Sender<String>) {
    let mut lines = BufReader::new(input).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send(line).await.is_err() {
            break;
        }
    }
}
fn challenge(backend: &str, line: &str, device: &mut bool, code_next: &mut bool) -> Option<Value> {
    let mut escape = false;
    let plain: String = line
        .chars()
        .filter(|c| {
            if *c == '\u{1b}' {
                escape = true
            }
            if escape {
                if c.is_ascii_alphabetic() {
                    escape = false
                }
                return false;
            }
            true
        })
        .collect();
    let line = plain.trim();
    if backend == "codex" {
        if line == "https://auth.openai.com/codex/device" {
            *device = true
        }
        if line.contains("Enter this one-time code") {
            *code_next = true
        } else if *code_next && !line.is_empty() {
            *code_next = false;
            if *device
                && line.len() <= 128
                && line.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Some(json!({"url":"https://auth.openai.com/codex/device","code":line}));
            }
        }
        return None;
    }
    let text = line
        .split_whitespace()
        .find(|s| s.starts_with("https://"))?;
    let url = reqwest::Url::parse(text).ok()?;
    let host = url.host_str()?;
    if matches!(
        (backend, host),
        ("claude", "claude.com" | "claude.ai" | "platform.claude.com")
            | ("acp:agy", "accounts.google.com")
    ) {
        Some(json!({"url":text,"input":"code"}))
    } else {
        None
    }
}
impl Login {
    pub(crate) fn busy(&self) -> bool {
        self.0
            .try_lock()
            .map_or(true, |jobs| jobs.values().any(|job| !job.input.is_closed()))
    }
    pub async fn auth(&self, m: &Value, custom: Option<String>) -> Reply {
        let b = s(m, "backend");
        let action = s(m, "action");
        if b == "mock" && action == "status" {
            return Ok(json!({"auth":"ready"}));
        }
        let (program, args, status, mut view) = flow(b)?;
        let program = custom.unwrap_or_else(|| crate::catalog::resolve_command(program));
        let mut jobs = self.0.lock().await;
        if m.get("loginId").is_some() || matches!(action, "submit" | "cancel") {
            let job = jobs
                .get_mut(b)
                .filter(|j| m["loginId"] == j.id)
                .ok_or_else(|| err("auth-flow-not-found", "this login is no longer current"))?;
            if action == "cancel" && !job.input.is_closed() {
                let _ = job.input.send(None);
                let _ = job
                    .state
                    .wait_for(|v| {
                        matches!(
                            s(v, "state"),
                            "failed" | "cancelled" | "completed" | "timed-out"
                        )
                    })
                    .await;
            }
            if action == "submit" {
                let code = s(m, "code").trim();
                if code.is_empty()
                    || code.contains(['\r', '\n'])
                    || job.state.borrow()["input"] != "code"
                {
                    return Err(bad("a code is not expected"));
                }
                job.input
                    .send(Some(code.into()))
                    .map_err(|_| bad("login ended"))?
            }
            return Ok(job.state.borrow().clone());
        }
        if let Some(job) = jobs.get(b).filter(|job| !job.input.is_closed()) {
            if action == "status" {
                let mut active = job.state.borrow().clone();
                active["auth"] = "unknown".into();
                return Ok(active);
            }
            return Err(err("auth-busy", "already signing in"));
        }
        if action != "login" {
            drop(jobs);
            let mut cmd = Command::new(&program);
            cmd.envs(crate::cli_env::current());
            if action == "logout" {
                if b != "acp:pi" {
                    return Err(err("unsupported", "this backend signs out in its own CLI"));
                }
                cmd.args(["auth", "logout"]);
            } else {
                cmd.args(status);
            }
            let result = tokio::time::timeout(Duration::from_secs(15), async {
                crate::drivers::spawn_piped(&mut cmd, Stdio::null(), Stdio::null(), Stdio::null())?
                    .wait()
                    .await
            })
            .await;
            view["auth"] = match result {
                Ok(Ok(code)) if code.success() && action != "logout" => "ready",
                Ok(Ok(_)) => "missing",
                _ => "unknown",
            }
            .into();
            return Ok(view);
        }
        let mut cmd = Command::new(&program);
        cmd.envs(crate::cli_env::current());
        cmd.args(args);
        if b == "acp:pi"
            && let Some(provider) = m["provider"].as_str()
        {
            cmd.arg(provider);
            view["provider"] = provider.into()
        }
        let mut child =
            crate::drivers::spawn_piped(&mut cmd, Stdio::piped(), Stdio::piped(), Stdio::piped())?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let (output, mut received) = mpsc::channel(16);
        tokio::spawn(lines(
            child.stdout.take().expect("piped stdout"),
            output.clone(),
        ));
        tokio::spawn(lines(child.stderr.take().expect("piped stderr"), output));
        let id = uid();
        view["state"] = "starting".into();
        view["loginId"] = id.clone().into();
        let (tx, state) = watch::channel(view.clone());
        let (input, mut actions) = mpsc::unbounded_channel::<Option<String>>();
        jobs.insert(b.into(), Job { id, state, input });
        let b = b.to_owned();
        let initial = view.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::sleep(Duration::from_secs(600));
            tokio::pin!(deadline);
            let mut device = false;
            let mut code_next = false;
            let outcome = loop {
                tokio::select! {
                   _=&mut deadline=>break "timed-out",
                   end=child.wait()=>break if end.is_ok_and(|s|s.success()){"completed"}else{"failed"},
                   cmd=actions.recv()=>{let Some(Some(code))=cmd else{break "cancelled"};if stdin.write_all(format!("{code}\n").as_bytes()).await.is_err(){break "failed"}let mut row=view.clone();row["state"]="submitting".into();tx.send_replace(row);},
                   Some(line)=received.recv()=>if let Some(details)=challenge(&b,&line,&mut device,&mut code_next){let mut row=view.clone();row["state"]="waiting".into();row.as_object_mut().expect("login state object").extend(details.as_object().expect("login details object").clone());tx.send_replace(row);}
                }
            };
            if let Err(e) = terminate(&mut child).await {
                eprintln!("end login: {e}")
            }
            view["state"] = outcome.into();
            tx.send_replace(view);
        });
        Ok(initial)
    }
}
