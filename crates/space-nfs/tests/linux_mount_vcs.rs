//! Real Linux kernel `mount -t nfs` + `git worktree` + `jj workspace` integration test.
//!
//! Runs automatically on Linux hosts with passwordless `sudo mount.nfs` (e.g. EC2 builders)
//! and skips when unavailable, except in CI. `kernel_mount.rs` checks who may use a mount.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

#[cfg(target_os = "linux")]
mod linux_e2e {
    use space_core::{
        crypto::{
            random_bytes, sign_commit_signing_cert, sign_commit_sshsig_and_attest,
            HybridSigningKeyPair, SpaceDomainKeys,
        },
        fakes::first_access,
        model::{AuthorIdentity, CommitVcs, IrohEndpointId, KeyId, SpaceName, WorkspaceName},
    };
    use space_nfs::{
        limits::OS_UNMOUNT_TIMEOUT_SECONDS, mount_space, unmount_space, ColdReadPolicy,
        EncryptedLocalStore, MountRequest, NfsEndpoint, NfsServer, NfsServerHandle,
        OfflineChunkHydrator, SpaceVfs,
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
        time::Duration,
    };

    const UNMOUNT_LIMIT: Duration = Duration::from_secs(OS_UNMOUNT_TIMEOUT_SECONDS);

    struct MountGuard {
        mountpoint: PathBuf,
    }

    impl Drop for MountGuard {
        fn drop(&mut self) {
            let _ = Command::new("sudo")
                .args(["-n", "umount", "-f", "-l"])
                .arg(&self.mountpoint)
                .status();
        }
    }

    fn can_mount_nfs() -> bool {
        let sudo_ok = Command::new("sudo")
            .args(["-n", "true"])
            .status()
            .is_ok_and(|s| s.success());
        let mount_nfs_ok =
            Path::new("/sbin/mount.nfs").exists() || Path::new("/usr/sbin/mount.nfs").exists();
        sudo_ok && mount_nfs_ok
    }

    fn run_ok(cmd: &mut Command) -> String {
        let out = cmd.output().expect("spawn command");
        assert!(
            out.status.success(),
            "command {:?} failed ({}):\nstdout: {}\nstderr: {}",
            cmd,
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn dir_contains_bytes(dir: &Path, needle: &[u8]) -> bool {
        let Ok(rd) = fs::read_dir(dir) else {
            return false;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if dir_contains_bytes(&path, needle) {
                    return true;
                }
            } else if let Ok(bytes) = fs::read(&path) {
                if bytes.windows(needle.len()).any(|w| w == needle) {
                    return true;
                }
            }
        }
        false
    }

    /// Serve `vfs`, and mount it with the kernel's client as the daemon does.
    async fn mount(vfs: &Arc<SpaceVfs>, mountpoint: &Path) -> (NfsServerHandle, MountGuard) {
        let server = NfsServer::bind(NfsEndpoint::LoopbackTcp, Arc::clone(vfs)).await;
        let server = server.unwrap();
        let request = MountRequest {
            space: vfs.space_name(),
            token: server.export_token(),
            mountpoint,
        };
        mount_space(server.address(), request).await.unwrap();
        server.activate().await.unwrap();
        let mountpoint = mountpoint.to_path_buf();
        (server, MountGuard { mountpoint })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn linux_nfs_mount_posix_git_worktree_and_jj_workspace() {
        if !can_mount_nfs() {
            assert!(std::env::var_os("CI").is_none(), "CI must be able to mount");
            eprintln!("skipping linux_nfs_mount test (no passwordless sudo or mount.nfs)");
            return;
        }

        let state_tmp = tempfile::tempdir().unwrap();
        let mount_tmp = tempfile::tempdir().unwrap();
        let mountpoint = mount_tmp.path().join("space-mnt");
        fs::create_dir_all(&mountpoint).unwrap();

        let k_local: [u8; 32] = random_bytes().unwrap();
        let store = Arc::new(
            EncryptedLocalStore::open(state_tmp.path(), k_local, 64 * 1024 * 1024).unwrap(),
        );
        let space_name = SpaceName::new("kleya-e2e").unwrap();
        let vfs = Arc::new(
            SpaceVfs::new(
                space_name.clone(),
                store,
                Arc::new(OfflineChunkHydrator),
                ColdReadPolicy::default(),
            )
            .unwrap(),
        );
        vfs.set_mount_root(Some(mountpoint.display().to_string()));

        let ws_git = WorkspaceName::new("dev-git").unwrap();
        let ws_jj = WorkspaceName::new("dev-jj").unwrap();
        vfs.activate_workspace_lease(&ws_git).unwrap();
        vfs.activate_workspace_lease(&ws_jj).unwrap();

        let root_kp = HybridSigningKeyPair::generate().unwrap();
        let commit_kp = HybridSigningKeyPair::generate().unwrap();
        let cert = sign_commit_signing_cert(
            &root_kp,
            root_kp.space_id(),
            ws_git.clone(),
            1,
            IrohEndpointId::from_bytes([0x99; 32]),
            AuthorIdentity::new("Kleya Linux", "linux-bot@example.com").unwrap(),
            commit_kp.public_key().clone(),
            1_760_000_000,
            1_760_086_400,
            None,
        )
        .unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&[1; 32], KeyId::FIRST);
        let access = first_access(&keys);
        vfs.update_allowed_signers(std::slice::from_ref(&cert), access.revocations())
            .unwrap();

        let (server, _guard) = mount(&vfs, &mountpoint).await;

        // Run all blocking kernel-NFS POSIX / git / jj calls on a dedicated blocking thread
        // so the Tokio NFSv3 server tasks always make forward progress.
        let mp_for_test = mountpoint.clone();
        let state_for_test = state_tmp.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            // 1. Virtual read-only allowed_signers visible via kernel NFSv3 and refuses writes.
            let allowed_path = mp_for_test.join("repo/.git/kleya-space/allowed_signers");
            let allowed_text = fs::read_to_string(&allowed_path).unwrap();
            assert!(allowed_text.contains("linux-bot@example.com namespaces=\"git\""));
            assert!(fs::write(&allowed_path, b"hack").is_err());

            // Verify real OpenSSH `ssh-keygen -Y verify` accepts our virtual `allowed_signers` + `SSHSIG`!
            if Command::new("ssh-keygen").arg("-?").output().is_ok() {
                let payload = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\nSigned commit\n";
                let signed = sign_commit_sshsig_and_attest(
                    &commit_kp,
                    &cert,
                    CommitVcs::Git,
                    payload,
                    None,
                    1_760_000_100,
                )
                .unwrap();
                let sig_tmp = state_for_test.join("test_commit.sig");
                let msg_tmp = state_for_test.join("test_commit.msg");
                fs::write(&sig_tmp, &signed.sshsig_pem).unwrap();
                fs::write(&msg_tmp, payload).unwrap();
                let msg_file = fs::File::open(&msg_tmp).unwrap();
                run_ok(
                    Command::new("ssh-keygen")
                        .args([
                            "-Y",
                            "verify",
                            "-f",
                            &allowed_path.display().to_string(),
                            "-I",
                            "linux-bot@example.com",
                            "-n",
                            "git",
                            "-O",
                            "verify-time=20251009120000Z",
                            "-s",
                            &sig_tmp.display().to_string(),
                        ])
                        .stdin(msg_file),
                );
                let _ = fs::remove_file(&sig_tmp);
                let _ = fs::remove_file(&msg_tmp);
            }

            // 2. Direct file creation in `repo/` outside `.git`/`.jj` fails with EACCES.
            assert!(fs::write(mp_for_test.join("repo/forbidden.txt"), b"no").is_err());

            // 3. Large multi-extent (> 100 KiB) POSIX write/read/rename inside leased workspace.
            let ws_git_dir = mp_for_test.join("ws/dev-git");
            let secret_marker = b"LINUX_KERNEL_NFSV3_ENCRYPTED_EXTENT_MARKER";
            let mut large_data = vec![b'K'; 140_000];
            large_data[70_000..70_000 + secret_marker.len()].copy_from_slice(secret_marker);
            let stage_file = ws_git_dir.join("stage.bin");
            let final_file = ws_git_dir.join("final.bin");
            fs::write(&stage_file, &large_data).unwrap();
            fs::rename(&stage_file, &final_file).unwrap();
            assert_eq!(fs::read(&final_file).unwrap(), large_data);
            fs::remove_file(&final_file).unwrap();

            // 4. Real `git init --bare` in `repo/.git` + `git worktree add` into `ws/dev-git`!
            let bare_git = mp_for_test.join("repo/.git");
            run_ok(Command::new("git").args(["init", "--bare"]).arg(&bare_git));
            run_ok(Command::new("git").arg("-C").arg(&bare_git).args([
                "config",
                "worktree.useRelativePaths",
                "true",
            ]));
            run_ok(
                Command::new("git")
                    .arg("-C")
                    .arg(&bare_git)
                    .args(["config", "gc.auto", "0"]),
            );
            // Remove empty `ws/dev-git` so `git worktree add` creates it cleanly, then add orphan branch.
            fs::remove_dir(&ws_git_dir).unwrap();
            run_ok(
                Command::new("git")
                    .arg("-C")
                    .arg(&bare_git)
                    .args(["worktree", "add", "--orphan", "-b", "main"])
                    .arg(&ws_git_dir),
            );
            let gitfile = fs::read_to_string(ws_git_dir.join(".git")).unwrap();
            assert!(
                gitfile.contains("../../repo/.git/worktrees/dev-git"),
                "expected relative gitdir pointer, got: {gitfile}"
            );
            fs::write(
                ws_git_dir.join("hello.rs"),
                b"fn main() { println!(\"kleya\"); }\n",
            )
            .unwrap();
            run_ok(
                Command::new("git")
                    .arg("-C")
                    .arg(&ws_git_dir)
                    .args(["add", "hello.rs"]),
            );
            run_ok(
                Command::new("git")
                    .arg("-C")
                    .arg(&ws_git_dir)
                    .env("GIT_AUTHOR_NAME", "Kleya Bot")
                    .env("GIT_AUTHOR_EMAIL", "bot@example.com")
                    .env("GIT_COMMITTER_NAME", "Kleya Bot")
                    .env("GIT_COMMITTER_EMAIL", "bot@example.com")
                    .args(["commit", "-m", "initial commit over loopback NFSv3"]),
            );
            let log_out = run_ok(Command::new("git").arg("-C").arg(&ws_git_dir).args([
                "log",
                "--oneline",
                "-n",
                "1",
            ]));
            assert!(log_out.contains("initial commit over loopback NFSv3"));

            // 5. Real `jj` colocated repo & `jj workspace add` if `jj` is installed on host!
            let jj_works = Command::new("jj")
                .arg("--version")
                .status()
                .is_ok_and(|s| s.success());
            assert!(jj_works || std::env::var_os("CI").is_none(), "CI needs jj");
            if jj_works {
                let jj_ws_root = mp_for_test.join("ws/dev-jj");
                let jj_primary = jj_ws_root.join("primary");
                let jj_secondary = jj_ws_root.join("secondary");
                fs::create_dir_all(&jj_primary).unwrap();
                run_ok(Command::new("jj").current_dir(&jj_primary).args([
                    "--config",
                    "user.name=Kleya JJ",
                    "--config",
                    "user.email=jj@example.com",
                    "git",
                    "init",
                ]));
                fs::write(
                    jj_primary.join("notes.txt"),
                    b"jj over pure-rust loopback nfsv3\n",
                )
                .unwrap();
                let jj_st = run_ok(Command::new("jj").current_dir(&jj_primary).args([
                    "--config",
                    "user.name=Kleya JJ",
                    "--config",
                    "user.email=jj@example.com",
                    "status",
                ]));
                assert!(jj_st.contains("notes.txt"), "jj status output: {jj_st}");

                run_ok(
                    Command::new("jj")
                        .current_dir(&jj_primary)
                        .args([
                            "--config",
                            "user.name=Kleya JJ",
                            "--config",
                            "user.email=jj@example.com",
                            "workspace",
                            "add",
                        ])
                        .arg(&jj_secondary),
                );
                let ws_list = run_ok(Command::new("jj").current_dir(&jj_secondary).args([
                    "--config",
                    "user.name=Kleya JJ",
                    "--config",
                    "user.email=jj@example.com",
                    "workspace",
                    "list",
                ]));
                assert!(
                    ws_list.contains("secondary"),
                    "jj workspace list: {ws_list}"
                );
            }

            // 6. Verify zero plaintext leaked on host storage directory.
            assert!(
                !dir_contains_bytes(&state_for_test, secret_marker),
                "plaintext extent data leaked on host disk!"
            );
        })
        .await
        .unwrap();

        unmount_space(&mountpoint, false, UNMOUNT_LIMIT)
            .await
            .unwrap();
        server.shutdown().await;
    }
}
