//! Backend modules for JLU DrCOM NG (Pure Rust).

pub mod autostart;
pub mod binding;
pub mod config;
pub mod daemon;
pub mod logbus;
pub mod netiface;
pub mod netprobe;
pub mod notify;
pub mod secrets;
pub mod selfcheck;
pub mod stats;
pub mod statusapi;
pub mod traffic;
pub mod updater;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_NAME: &str = "JLU-DrCOM-NG";
pub const REPO_URL: &str = "https://github.com/hZsFN/jlu-drcom-ng";
pub const GUIDE_URL: &str = "https://github.com/hZsFN/jlu-drcom-ng/blob/main/docs/troubleshooting.md";
