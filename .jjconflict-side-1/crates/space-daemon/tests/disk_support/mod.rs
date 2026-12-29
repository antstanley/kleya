//! Directories on a real disk, in which tests of local copies work, and Git in them.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

/// Deletes itself, also with directories in it that nobody may write to, as those of a copy.
pub struct DiskDir(tempfile::TempDir);

impl DiskDir {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for DiskDir {
    fn drop(&mut self) {
        let chmod = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(self.path())
            .status();
        // A test may have failed already, so nothing here may panic.
        drop(chmod);
    }
}

/// A directory on a disk, because `/tmp` can be in memory, where no copy is made.
/// `KLEYA_COPY_TEST_DIR` names one on another file system.
pub fn disk_dir() -> DiskDir {
    let other = std::env::var_os("KLEYA_COPY_TEST_DIR").map(PathBuf::from);
    let dir = other.unwrap_or_else(|| env!("CARGO_TARGET_TMPDIR").into());
    DiskDir(tempfile::tempdir_in(dir).unwrap())
}

/// Git without the configuration of whoever runs the test.
pub fn git_in(dir: &Path, args: &[&str]) -> Output {
    let identity = [
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ];
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(identity)
        .output()
        .unwrap()
}

/// A program that writes to a file through a mapping, one byte for each line it gets.
pub struct Mapped(Child);

impl Mapped {
    pub fn new(path: &Path) -> Self {
        let program = "import mmap,sys\n\
            f=open(sys.argv[1],'r+b')\n\
            m=mmap.mmap(f.fileno(),0)\n\
            for line in sys.stdin:\n\
            \x20m[0]=ord(line[0])\n\
            \x20print('ok',flush=True)\n";
        let child = Command::new("python3")
            .args(["-c", program])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    pub fn write(&mut self, byte: char) {
        writeln!(self.0.stdin.as_mut().unwrap(), "{byte}").unwrap();
        let mut said = [0; 3];
        let out = self.0.stdout.as_mut().unwrap();
        out.read_exact(&mut said).unwrap();
        assert_eq!(&said, b"ok\n");
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}
