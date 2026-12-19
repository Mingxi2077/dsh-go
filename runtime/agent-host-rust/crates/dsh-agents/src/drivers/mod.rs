use crate::{Reply, failed, s, uid};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{io, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    sync::mpsc,
};
pub mod acp;
pub mod claude;
pub mod codex;
pub mod dsh;
pub mod mock;
pub mod pi;
#[derive(Clone)]
pub struct Spec {
    pub backend: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub resume: Option<String>,
    pub mode: Option<String>,
    pub mcp: Option<Value>,
    pub environment: std::collections::BTreeMap<String, String>,
}
impl Spec {
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        if self.backend == "acp:gemini" && self.environment.contains_key("GEMINI_CLI_HOME") {
            c.env_remove("GOOGLE_API_KEY")
                .env_remove("GOOGLE_GENAI_USE_VERTEXAI")
                .env_remove("GOOGLE_GEMINI_BASE_URL");
        }
        if self.backend.starts_with("acp:custom-")
            && self.environment.contains_key("ANTHROPIC_BASE_URL")
        {
            c.env_remove("ANTHROPIC_API_KEY")
                .env_remove("ANTHROPIC_AUTH_TOKEN");
        }
        c.args(&self.args)
            .current_dir(&self.cwd)
            .envs(&self.environment);
        c
    }
}
#[derive(Debug)]
pub enum Control {
    Cancel,
    Answer(String, Value),
    Stop,
}
pub type Input = mpsc::UnboundedReceiver<Control>;
pub type Events = mpsc::UnboundedSender<Value>;
#[async_trait]
pub trait AgentDriver: Send {
    fn id(&self) -> &str;
    fn codex_controls(&self) -> Option<codex::Controls> {
        None
    }
    async fn shutdown(&mut self) -> io::Result<()> {
        Ok(())
    }
    async fn turn(&mut self, input: Value, controls: &mut Input, events: &Events) -> Reply;
}
pub async fn open(
    spec: Spec,
    pool: &codex::Pool,
) -> Result<Box<dyn AgentDriver>, crate::ChannelError> {
    tokio::time::timeout(Duration::from_secs(60), open_driver(spec, pool))
        .await
        .map_err(|_| crate::err("timeout", "driver open timed out"))?
}
async fn open_driver(
    spec: Spec,
    pool: &codex::Pool,
) -> Result<Box<dyn AgentDriver>, crate::ChannelError> {
    Ok(match spec.backend.as_str() {
        "mock" => Box::new(mock::Mock::new(spec.resume)),
        "codex" => Box::new(pool.lease(spec).await?),
        "claude" => Box::new(claude::Claude::new(spec)),
        "dsh" => Box::new(dsh::Dsh::owned(spec).await?),
        "acp:pi" => Box::new(pi::open(spec).await?),
        _ => Box::new(acp::Acp::open(spec).await?),
    })
}
fn emit(out: &Events, event: Value) {
    let _ = out.send(event);
}
fn delta(out: &Events, kind: &str, text: &str) {
    emit(
        out,
        json!({"type":"assistant.delta","delta":{"kind":kind,"text":text}}),
    )
}
fn permission(out: &Events, id: &Value, details: &Value) {
    let options = if let Some(offered) = details["options"].as_array() {
        offered.iter().map(|opt|json!({"id":opt["optionId"],"label":opt["name"],"kind":match s(opt,"kind"){"allow_once"=>"allow-once","allow_always"=>"allow-always",_=>"reject"}})).collect::<Vec<_>>()
    } else {
        vec![
            json!({"id":"allow-once","label":"Allow","kind":"allow-once"}),
            json!({"id":"reject","label":"Reject","kind":"reject"}),
        ]
    };
    let title = details["title"]
        .as_str()
        .or_else(|| details["tool_name"].as_str())
        .or_else(|| details["toolCall"]["title"].as_str())
        .unwrap_or("Permission");
    emit(
        out,
        json!({"type":"permission.request","request":{"requestId":id_string(id),"details":details,"name":details["tool_name"],"title":title,"options":options,"input":details["input"],"command":details["command"]}}),
    )
}
fn id_string(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}
#[cfg(unix)]
use tokio::process::Child;
#[cfg(windows)]
pub(crate) struct Child {
    job: dsh_os::ManagedChild,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<tokio::process::ChildStderr>,
}
#[cfg(windows)]
impl Child {
    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.stdin.take();
        loop {
            if let Some(exit) = self.job.try_wait()? {
                return Ok(exit);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
#[cfg(windows)]
fn batch_wrapper(command: &Command) -> io::Result<Option<Command>> {
    use std::ffi::OsString;

    let source = command.as_std();
    let program = PathBuf::from(source.get_program());
    let is_batch = program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    if !is_batch {
        return Ok(None);
    }

    let args = source.get_args().map(OsString::from).collect::<Vec<_>>();
    let line = dsh_os::batch_command_line(&program, &args)?;
    let cwd = source.get_current_dir().map(PathBuf::from);
    let envs = source
        .get_envs()
        .map(|(key, value)| (OsString::from(key), value.map(OsString::from)))
        .collect::<Vec<_>>();
    use std::os::windows::process::CommandExt;
    let mut wrapper = Command::new("cmd.exe");
    let mut raw_args = OsString::from("/d /v:off /s /c ");
    raw_args.push(line);
    wrapper.as_std_mut().raw_arg(raw_args);
    if let Some(cwd) = cwd {
        wrapper.current_dir(cwd);
    }
    for (key, value) in envs {
        if let Some(value) = value {
            wrapper.env(key, value);
        } else {
            wrapper.env_remove(key);
        }
    }
    Ok(Some(wrapper))
}

pub(crate) fn spawn_piped(
    command: &mut Command,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> io::Result<Child> {
    #[cfg(unix)]
    {
        command
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
    }
    #[cfg(windows)]
    {
        use dsh_os::{ExternalProcess, JobBroker, ProcessBroker};
        let mut wrapper = batch_wrapper(command)?;
        let launch = if let Some(wrapper) = &mut wrapper {
            wrapper.stdin(stdin).stdout(stdout).stderr(stderr)
        } else {
            command.stdin(stdin).stdout(stdout).stderr(stderr)
        };
        let ExternalProcess::Owned(mut job) = JobBroker.spawn_owned(launch.as_std_mut())? else {
            return Err(io::Error::other(
                "broker returned borrowed process for owned launch",
            ));
        };
        Ok(Child {
            stdin: job.stdin.take().map(ChildStdin::from_std).transpose()?,
            stdout: job.stdout.take().map(ChildStdout::from_std).transpose()?,
            stderr: job
                .stderr
                .take()
                .map(tokio::process::ChildStderr::from_std)
                .transpose()?,
            job,
        })
    }
}
pub(crate) async fn output(command: &mut Command) -> io::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;
    let mut child = spawn_piped(command, Stdio::null(), Stdio::piped(), Stdio::piped())?;
    let (mut out, mut err) = (
        child.stdout.take().expect("piped stdout"),
        child.stderr.take().expect("piped stderr"),
    );
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (status, _, _) = tokio::try_join!(
        child.wait(),
        out.read_to_end(&mut stdout),
        err.read_to_end(&mut stderr)
    )?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}
pub(crate) fn owned(command: &mut Command) -> io::Result<Child> {
    spawn_piped(command, Stdio::piped(), Stdio::piped(), Stdio::null())
}
#[cfg(windows)]
pub(crate) async fn terminate(child: &mut Child) -> io::Result<()> {
    child.job.terminate()?;
    child.wait().await?;
    Ok(())
}
#[cfg(unix)]
pub(crate) async fn terminate(child: &mut Child) -> io::Result<()> {
    if let Some(pid) = child.id() {
        let status = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .output()
            .await?;
        if !status.status.success() && child.try_wait()?.is_none() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&status.stderr).into_owned(),
            ));
        }
        child.wait().await?;
    }
    Ok(())
}
struct Process {
    child: Child,
    writer: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}
impl Process {
    fn spawn(spec: &Spec) -> io::Result<Self> {
        Self::with_stderr(spec, Stdio::null())
    }
    fn with_stderr(spec: &Spec, stderr: Stdio) -> io::Result<Self> {
        let mut child = spawn_piped(&mut spec.command(), Stdio::piped(), Stdio::piped(), stderr)?;
        let writer = child.stdin.take().expect("piped stdin");
        let lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        Ok(Self {
            child,
            writer,
            lines,
        })
    }
    async fn send(&mut self, m: Value) -> io::Result<()> {
        self.writer.write_all(format!("{m}\n").as_bytes()).await
    }
    async fn read(&mut self) -> Reply {
        self.read_optional()
            .await?
            .ok_or_else(|| failed("agent stdout closed"))
    }
    async fn read_optional(&mut self) -> Result<Option<Value>, crate::ChannelError> {
        self.lines
            .next_line()
            .await?
            .map(|line| serde_json::from_str(&line).map_err(failed))
            .transpose()
    }
    async fn rpc(&mut self, id: u64, method: &str, params: Value) -> Reply {
        self.send(json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}))
            .await?;
        loop {
            let row = tokio::time::timeout(Duration::from_secs(30), self.read())
                .await
                .map_err(failed)??;
            if row["id"] == id {
                return result(row);
            }
        }
    }
}
fn result(row: Value) -> Reply {
    if let Some(error) = row.get("error") {
        Err(failed(error))
    } else {
        Ok(row["result"].clone())
    }
}

#[cfg(all(test, windows))]
mod windows_batch_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    #[tokio::test]
    async fn batch_launcher_keeps_pipes_environment_and_job_tree() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let echo = dir.path().join("echo.cmd");
        std::fs::write(&echo, "@echo off\r\necho %DSH_BATCH_TEST%\r\n")?;
        let mut command = Command::new(&echo);
        command.env("DSH_BATCH_TEST", "batch-ok");
        let mut child = spawn_piped(&mut command, Stdio::null(), Stdio::piped(), Stdio::piped())?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("batch stdout was not piped"))?
            .read_to_end(&mut output)
            .await?;
        let output = String::from_utf8_lossy(&output).into_owned();
        let status = child.wait().await?;
        let mut error = Vec::new();
        child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("batch stderr was not piped"))?
            .read_to_end(&mut error)
            .await?;
        let error = String::from_utf8_lossy(&error);
        assert!(
            status.success(),
            "{status:?}; stdout={output:?}; stderr={error:?}"
        );
        assert!(output.contains("batch-ok"));

        let tree = dir.path().join("tree.cmd");
        std::fs::write(
            &tree,
            r#"@echo off
start "" /b ping.exe -t 127.0.0.1 >nul
echo ready
timeout /t 60 /nobreak >nul
"#,
        )?;
        let mut command = Command::new(tree);
        let mut child = spawn_piped(&mut command, Stdio::null(), Stdio::piped(), Stdio::piped())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("batch stdout was not piped"))?;
        let mut lines = BufReader::new(stdout).lines();
        assert_eq!(lines.next_line().await?.as_deref(), Some("ready"));
        tokio::time::timeout(Duration::from_secs(3), async {
            while child.job.active_processes()? < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            io::Result::Ok(())
        })
        .await
        .map_err(io::Error::other)??;
        child.job.terminate()?;
        child.wait().await?;
        assert_eq!(child.job.active_processes()?, 0);
        Ok(())
    }
}
