pub mod discovery;
pub mod gateway;
pub mod hive;
pub mod identity;
pub mod noise;
pub mod pair;
pub mod room_log;
pub mod wire;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after Unix epoch")
        .as_millis() as u64
}
fn invalid(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}
