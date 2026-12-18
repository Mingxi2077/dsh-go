use super::*;
// Pi exposes the same session protocol through pi-acp.
pub async fn open(spec: Spec) -> Result<acp::Acp, crate::ChannelError> {
    acp::Acp::open(spec).await
}
