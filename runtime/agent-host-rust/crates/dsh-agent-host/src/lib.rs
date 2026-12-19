pub mod daemon;
mod gateway;
mod hive;
#[cfg(windows)]
mod tray;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
