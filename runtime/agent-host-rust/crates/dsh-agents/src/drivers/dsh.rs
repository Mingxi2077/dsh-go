use super::*;
use dsh_os::{ExternalProcess, ProcessBroker};
pub struct Dsh {
    inner: acp::Acp,
}
impl Dsh {
    pub async fn owned(spec: Spec) -> Result<Self, crate::ChannelError> {
        Ok(Self {
            inner: acp::Acp::open(spec).await?,
        })
    }
    pub fn connect(
        broker: &dyn ProcessBroker,
        pid: Option<u32>,
        spec: &Spec,
    ) -> io::Result<ExternalProcess> {
        match pid {
            Some(pid) => broker.borrow(pid),
            None => broker.spawn_owned(spec.command().as_std_mut()),
        }
    }
}
#[async_trait]
impl AgentDriver for Dsh {
    async fn shutdown(&mut self) -> io::Result<()> {
        self.inner.shutdown().await
    }
    fn id(&self) -> &str {
        self.inner.id()
    }
    async fn turn(&mut self, input: Value, ctl: &mut Input, out: &Events) -> Reply {
        self.inner.turn(input, ctl, out).await
    }
}
