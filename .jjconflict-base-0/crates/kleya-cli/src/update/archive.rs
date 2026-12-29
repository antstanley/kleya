//! Taking the executable out of a verified release archive.
//!
//! The archive is unpacked by the system's `tar`, as the release's own
//! installer script does, so no decompressor is built into Kleya. Only the
//! one member is taken, into a directory nobody else can write to.
use super::release::{failed, ReleaseBinary};
use kleya_core::Result;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

/// Unpack the executable of `binary` from `archive` into `dir` and return its
/// path.
pub async fn extract(
    archive: &Path,
    binary: &ReleaseBinary,
    target: &str,
    dir: &Path,
) -> Result<PathBuf> {
    let member = binary.member(target);
    let run = Command::new("tar")
        .arg("-xJf")
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .arg(&member)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_mins(2), run)
        .await
        .map_err(|_| failed("unpacking the release archive timed out"))?
        .map_err(|e| failed(format!("cannot run tar to unpack the release archive: {e}")))?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let said: String = said.chars().filter(|c| !c.is_control()).take(200).collect();
        return Err(failed(format!(
            "tar could not unpack {member} from the release archive (it needs xz support): {said}"
        )));
    }
    let path = dir.join(member);
    if !path.symlink_metadata()?.is_file() {
        return Err(failed(format!(
            "the release archive holds no {} executable",
            binary.binary
        )));
    }
    Ok(path)
}

async fn run(exe: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    // A file that some process still holds open for writing cannot be run.
    // Another thread's child may hold this one for the moment between its
    // fork and its exec, so that refusal is given a few chances to pass.
    let mut tries = 0;
    loop {
        let out = Command::new(exe)
            .args(args)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        tries += 1;
        match out {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            out => return out,
        }
    }
}

/// How long an executable may take to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);

/// What an executable prints for `args`, if it runs at all on this machine.
pub async fn says(exe: &Path, args: &[&str]) -> Result<String> {
    let out = tokio::time::timeout(ANSWER_TIMEOUT, run(exe, args))
        .await
        .map_err(|_| failed("the new executable did not answer"))?
        .map_err(|e| failed(format!("the new executable does not run here: {e}")))?;
    if !out.status.success() {
        return Err(failed("the new executable does not run here"));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::release::published;
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    /// An archive laid out as a release's, holding `script` as the executable
    /// of `binary`.
    pub(crate) fn packed(
        dir: &Path,
        binary: &ReleaseBinary,
        target: &str,
        script: &str,
    ) -> Result<PathBuf> {
        let exe = dir.join(binary.member(target));
        let root = dir.join(format!("{}-{target}", binary.package));
        fs::create_dir_all(&root)?;
        fs::write(root.join("README.md"), "read me")?;
        fs::write(&exe, script)?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        let archive = dir.join(binary.archive(target));
        let status = std::process::Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(dir)
            .arg(format!("{}-{target}", binary.package))
            .status()?;
        assert!(status.success());
        fs::remove_dir_all(root)?;
        Ok(archive)
    }

    fn named(binary: &str) -> Result<&'static ReleaseBinary> {
        published(binary).ok_or_else(|| failed(format!("{binary} is not in the table")))
    }

    #[tokio::test]
    async fn only_the_executable_is_taken_from_the_archive() -> Result<()> {
        let from = tempfile::tempdir()?;
        let to = tempfile::tempdir()?;
        let target = "aarch64-unknown-linux-gnu";
        // The archive is named after the package, the executable is not.
        for (name, member) in [
            ("kleya", "kleya-cli-aarch64-unknown-linux-gnu/kleya"),
            (
                "kleya-noded",
                "node-daemon-aarch64-unknown-linux-gnu/kleya-noded",
            ),
        ] {
            let binary = named(name)?;
            let script = format!("#!/bin/sh\necho {name} 9.9.9\n");
            let archive = packed(from.path(), binary, target, &script)?;
            let exe = extract(&archive, binary, target, to.path()).await?;
            assert_eq!(exe, to.path().join(member));
            assert!(!exe.with_file_name("README.md").exists());
            assert_eq!(says(&exe, &["--version"]).await?, format!("{name} 9.9.9"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_archive_without_the_executable_or_that_is_no_archive_is_refused() -> Result<()> {
        let from = tempfile::tempdir()?;
        let to = tempfile::tempdir()?;
        let kleya = named("kleya")?;
        let archive = packed(from.path(), kleya, "x86_64-unknown-linux-gnu", "x")?;
        // Built for another target, so the member has another name.
        let wrong = extract(&archive, kleya, "aarch64-unknown-linux-gnu", to.path()).await;
        assert!(wrong.is_err());
        // Built for the same target, from another package.
        let kleyad = named("kleyad")?;
        let other = extract(&archive, kleyad, "x86_64-unknown-linux-gnu", to.path()).await;
        assert!(other.is_err());
        let junk = from.path().join("junk.tar.xz");
        fs::write(&junk, b"not an archive")?;
        let text = extract(&junk, kleya, "x86_64-unknown-linux-gnu", to.path())
            .await
            .err()
            .map_or_default(|e| e.to_string());
        assert!(text.contains("tar could not unpack"), "{text}");
        Ok(())
    }

    #[tokio::test]
    async fn an_executable_that_fails_or_cannot_run_says_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("kleya");
        fs::write(&exe, "#!/bin/sh\nexit 3\n")?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        assert!(says(&exe, &["--version"]).await.is_err());
        fs::write(&exe, [0x7f, b'E', b'L', b'F', 0, 0, 0, 0])?;
        assert!(says(&exe, &["--version"]).await.is_err());
        assert!(says(&dir.path().join("missing"), &[]).await.is_err());
        Ok(())
    }
}
