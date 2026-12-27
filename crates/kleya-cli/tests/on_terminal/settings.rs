//! The settings of a terminal, to compare them before and after a command.

use nix::sys::termios::{tcgetattr, ControlFlags, InputFlags, LocalFlags, OutputFlags};
use std::os::fd::OwnedFd;

pub type Settings = (InputFlags, OutputFlags, ControlFlags, LocalFlags, Vec<u8>);

/// What a program can set. macOS sets `PENDIN` by itself when a terminal is no longer raw.
pub fn settings(terminal: &OwnedFd) -> Settings {
    let now = tcgetattr(terminal).unwrap();
    (
        now.input_flags,
        now.output_flags,
        now.control_flags,
        now.local_flags - LocalFlags::PENDIN,
        now.control_chars.to_vec(),
    )
}
