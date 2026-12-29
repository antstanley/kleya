//! Runs a command on a pseudo-terminal, for the tests of its questions.

use crate::own_config::without_config;
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use std::{
    fs,
    io::{Read as _, Write as _},
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

mod settings;
use settings::{settings, Settings};

/// Longest wait for a command to do what a test expects.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// A command whose stdin and stderr are a terminal.
pub struct OnTerminal {
    pub child: Child,
    keyboard: fs::File,
    /// Kept open, so that the settings of the terminal can be read after the command.
    terminal: OwnedFd,
    before: Settings,
    screen: Arc<Mutex<String>>,
}

impl OnTerminal {
    pub fn start(command: Command, typed_ahead: &str) -> Self {
        Self::launch(command, typed_ahead, false)
    }

    /// The same with stdout on the terminal too, which a command for a shell needs.
    #[allow(dead_code)] // Not every test file does.
    pub fn start_whole(command: Command) -> Self {
        Self::launch(command, "", true)
    }

    fn launch(mut command: Command, typed_ahead: &str, whole: bool) -> Self {
        let pty = nix::pty::openpty(None, None).unwrap();
        let before = settings(&pty.slave);
        let mut keyboard = fs::File::from(pty.master);
        keyboard.write_all(typed_ahead.as_bytes()).unwrap();
        command.stdin(Stdio::from(pty.slave.try_clone().unwrap()));
        command.stderr(Stdio::from(pty.slave.try_clone().unwrap()));
        if whole {
            command.stdout(Stdio::from(pty.slave.try_clone().unwrap()));
        }
        let child = command.spawn().unwrap();
        drop(command);
        let screen = Arc::new(Mutex::new(String::new()));
        let shown = Arc::clone(&screen);
        let mut output = keyboard.try_clone().unwrap();
        // Ends with an error once every handle of the terminal is closed.
        std::thread::spawn(move || {
            let mut bytes = [0; 1024];
            while let Ok(count @ 1..) = output.read(&mut bytes) {
                let text = String::from_utf8_lossy(&bytes[..count]);
                shown.lock().unwrap().push_str(&text);
            }
        });
        Self {
            child,
            keyboard,
            terminal: pty.slave,
            before,
            screen,
        }
    }

    /// What is shown, apart from the configuration file of the test.
    pub fn screen(&self) -> String {
        without_config(&self.screen.lock().unwrap())
    }

    pub async fn wait_for(&self, text: &str) {
        let started = Instant::now();
        while !self.screen().contains(text) {
            assert!(
                started.elapsed() < PATIENCE,
                "no {text:?}: {}",
                self.screen()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn enter(&mut self, text: &str) {
        self.keyboard.write_all(text.as_bytes()).unwrap();
    }

    pub fn interrupt(&self) {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).unwrap());
        kill(pid, Signal::SIGINT).unwrap();
    }

    /// Exit code, stdout if it was a pipe, and what the terminal showed.
    pub async fn end(mut self) -> (i32, String, String) {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > PATIENCE {
                self.child.kill().unwrap();
                panic!("the command does not end: {}", self.screen());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(settings(&self.terminal), self.before);
        let mut stdout = String::new();
        if let Some(mut pipe) = self.child.stdout.take() {
            pipe.read_to_string(&mut stdout).unwrap();
        }
        // Let the last output arrive.
        tokio::time::sleep(Duration::from_millis(50)).await;
        (status.code().unwrap(), stdout, self.screen())
    }
}
