//! A supervisor in a directory of its own, and what a test asks of it.

use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::{fs::PermissionsExt as _, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const PATIENCE: Duration = Duration::from_secs(30);

/// A supervisor with its files in a directory of its own.
pub struct Host {
    pub dir: tempfile::TempDir,
    pub units: Vec<Value>,
    supervisor: Option<Child>,
}

impl Host {
    pub fn new() -> Self {
        // The path of a socket is short.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            units: Vec::new(),
            supervisor: None,
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Add a unit that runs `script` in the directory of the host. `$1` is the instance.
    pub fn unit(&mut self, name: &str, script: &str, stop_seconds: u64) -> &mut Value {
        let script = format!("cd {}\n{script}", self.dir.path().display());
        self.units.push(json!({
            "name": name, "argv": ["/bin/sh", "-c", script, "sh"], "restart": "on-failure",
            "stop_seconds": stop_seconds, "output": "log",
        }));
        self.units.last_mut().unwrap()
    }

    pub fn hook(&self, name: &str, script: &str) -> String {
        let path = self.path(name);
        let text = format!("#!/bin/sh\ncd {}\n{script}\n", self.dir.path().display());
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    pub fn write_config(&self) {
        let user = nix::unistd::User::from_uid(nix::unistd::geteuid());
        let user = user.unwrap().unwrap().name;
        let config = json!({"version": 1, "user": user, "units": self.units});
        fs::write(self.path("supervise.json"), config.to_string()).unwrap();
        let mode = fs::Permissions::from_mode(0o644);
        fs::set_permissions(self.path("supervise.json"), mode).unwrap();
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleyad"));
        command.arg("supervise");
        for (flag, name) in [
            ("--config", "supervise.json"),
            ("--socket-dir", "socket"),
            ("--run-dir", "run"),
            ("--log-dir", "log"),
        ] {
            command.arg(flag).arg(self.path(name));
        }
        // A variable that no unit may see.
        command
            .env("KLEYA_TEST_MARK", "mark")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        command
    }

    pub fn start(&mut self) {
        self.write_config();
        let log = fs::File::create(self.path("container.log")).unwrap();
        let mut command = self.command();
        command.stdout(log.try_clone().unwrap()).stderr(log);
        self.supervisor = Some(command.spawn().unwrap());
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// Wait until `done`, and show what the supervisor said if that does not come.
    pub fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let begun = Instant::now();
        while !done(self) {
            let said = self.read("container.log");
            assert!(begun.elapsed() < PATIENCE, "{what}\n{said}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn until_text(&self, file: &str, text: &str) {
        let what = format!("no {text:?} in {file}");
        self.until(&what, |host| host.read(file).contains(text));
    }

    /// Send a signal and wait for the end. Returns whether that was in order, and how long it took.
    pub fn stop(&mut self, signal: Signal) -> (bool, Duration) {
        let begun = Instant::now();
        let mut supervisor = self.supervisor.take().unwrap();
        let pid = Pid::from_raw(supervisor.id().try_into().unwrap()).unwrap();
        kill_process(pid, signal).unwrap();
        let status = supervisor.wait().unwrap();
        (status.success(), begun.elapsed())
    }

    pub fn send(&self, line: &[u8]) -> String {
        let mut stream = UnixStream::connect(self.path("socket/supervise.sock")).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        // The supervisor may close the connection before it has read everything.
        let _ = stream.write_all(line);
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        reply
    }

    pub fn ask(&self, action: &str, unit: &str, instance: Option<&str>) -> String {
        let mut request = json!({"version": 1, "action": action, "unit": unit});
        if let Some(instance) = instance {
            request["instance"] = json!(instance);
        }
        let reply: Value =
            serde_json::from_str(&self.send(format!("{request}\n").as_bytes())).unwrap();
        reply["state"].as_str().unwrap().to_owned()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.supervisor.is_some() {
            self.stop(Signal::TERM);
        }
    }
}
