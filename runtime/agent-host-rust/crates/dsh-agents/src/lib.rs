pub mod channel;
pub mod channel_gateway;
pub mod channels_v2;
pub mod gateway_translate;
pub mod peers_mcp;
pub use channel::{AgentChannel, AgentOp, ChannelError};
use dsh_os::{ExternalProcess, ProcessBroker};
use dsh_protocol::room_log::RoomLog;
use dsh_storage::{CoreStore, Mutation};
use dsh_types::{HiveHostId, InstanceId, TurnToken};
use serde_json::Value;
use std::{io, path::Path};

pub trait AgentHub: AgentChannel {
    fn restore(&mut self, store: &CoreStore) -> io::Result<()>;
    fn pending_changes(&self) -> &Mutation;
    fn cancel(&mut self, instance: InstanceId, turn: TurnToken) -> Result<(), ChannelError>;
}
pub trait RoomsCoordinator {
    fn host(&self) -> &HiveHostId;
    fn room(&self, id: &str) -> Option<&dyn RoomLog>;
    fn host_idle(&mut self, host: &HiveHostId);
}
pub trait AskRoot {
    fn ask(&mut self, key: &str, prompt: Value) -> Result<String, ChannelError>;
    fn answer(&mut self, key: &str, ask: &str, answer: Value) -> Result<(), ChannelError>;
}
pub trait CliDriver {
    fn launch(&self, broker: &dyn ProcessBroker, cwd: &Path) -> io::Result<ExternalProcess>;
    fn submit(&mut self, turn: TurnToken, input: Value) -> io::Result<()>;
    fn cancel(&mut self, turn: TurnToken) -> io::Result<()>;
}
pub mod mcp;
pub mod updater;
pub use mcp::run_peers_mcp_stdio;
pub(crate) type Reply = Result<Value, ChannelError>;
fn err(code: &str, message: impl ToString) -> ChannelError {
    ChannelError {
        code: code.into(),
        message: message.to_string(),
    }
}
fn bad(message: impl ToString) -> ChannelError {
    err("bad-request", message)
}
fn failed(message: impl ToString) -> ChannelError {
    err("failed", message)
}
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after Unix epoch")
        .as_millis() as u64
}
fn uid() -> String {
    use base64::Engine;
    let mut bytes = [0; 24];
    getrandom::fill(&mut bytes).expect("OS random");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}
impl From<io::Error> for ChannelError {
    fn from(e: io::Error) -> Self {
        failed(e)
    }
}
impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ChannelError {}
pub mod catalog;
mod claude_history;
pub mod commands;
pub mod drivers;
mod files;
pub mod hub;
pub mod install;
pub mod login;
pub mod peers;
pub mod rooms;
pub mod session;
pub use hub::Hub;
pub mod server;
mod web;
pub use server::{HostHttpService, PeerContext, run_daemon};
pub mod gateway;
mod handoff;
mod history;
pub mod wire_io;
pub use wire_io::{WireIngress, WireIo};
mod asks;

mod acp_env;
mod cli_env;
mod cli_paths;
mod oauth_detect;
mod wsl_scan;
#[cfg(test)]
fn fixture_cli(hub: &Hub, backend: &str, script: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(hub.root.join("fixture.cjs"), script)?;
    #[cfg(windows)]
    let path = hub.root.join("fixture.exe");
    #[cfg(windows)]
    {
        // A batch launcher cannot carry the quoted MCP JSON argument.
        let source = hub.root.join("fixture.rs");
        std::fs::write(
            &source,
            r#"fn main(){
            let status=std::process::Command::new("node").arg("fixture.cjs").args(std::env::args_os().skip(1)).status().unwrap();
            std::process::exit(status.code().unwrap_or(1));
        }"#,
        )?;
        assert!(
            std::process::Command::new("rustc")
                .arg(source)
                .arg("-o")
                .arg(&path)
                .status()?
                .success()
        );
    }
    #[cfg(unix)]
    let path = hub.root.join("fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&path, "#!/bin/sh\nexec node fixture.cjs \"$@\"\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    }
    hub.catalog
        .lock()
        .unwrap()
        .set_path(backend, &serde_json::json!(path))?;
    Ok(())
}
