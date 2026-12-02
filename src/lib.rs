pub mod config;
pub mod control;
pub mod core;
pub mod platform;
pub mod storage;
pub mod sync;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const AGENT_NAME: &str = "mek-everyday-keeper-desktop-client";

pub fn target_os() -> &'static str {
    std::env::consts::OS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_name_are_defined() {
        assert!(!VERSION.is_empty());
        assert_eq!(AGENT_NAME, "mek-everyday-keeper-desktop-client");
        assert!(!target_os().is_empty());
    }
}
