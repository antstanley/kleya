//! Embedded bootstrap script + ghostty terminfo source.

#![allow(missing_docs)]

pub const SETUP_TEMPLATE: &str = include_str!("../assets/setup_devbox.sh.j2");

pub const GHOSTTY_TERMINFO: &str = include_str!("../assets/ghostty.terminfo");

pub const SESSION_HELPER: &str = include_str!("../assets/session.py");

pub const SERVICE_GUARD: &str = include_str!("../assets/service.sh");
pub const SERVICE_INSTALL: &str = include_str!("../assets/install_service.sh");

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assets_are_non_empty() {
        assert_ne!(SETUP_TEMPLATE, "");
        assert_ne!(GHOSTTY_TERMINFO, "");
    }
}
