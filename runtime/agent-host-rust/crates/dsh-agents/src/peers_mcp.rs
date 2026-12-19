use std::{io, path::PathBuf};
#[derive(Debug, PartialEq, Eq)]
pub struct PeersMcpConfig(pub PathBuf);
pub trait PeersMcp {
    fn serve_stdio(&mut self, config: PeersMcpConfig) -> io::Result<()>;
}

pub struct Stdio;
impl PeersMcp for Stdio {
    fn serve_stdio(&mut self, config: PeersMcpConfig) -> io::Result<()> {
        crate::run_peers_mcp_stdio(config.0)
    }
}
