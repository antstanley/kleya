//! Stand-in for the kernel's NFS client and the operating system's mount commands.

use super::nfs_client::RpcClient;
use async_trait::async_trait;
use space_core::{
    model::{MountSupport, SpaceName},
    Result, SpaceError,
};
use space_daemon::os_mount::{OsMounts, SystemMounts, WrittenBack};
use space_nfs::{
    proto::{nfs_proc, NFS_PROGRAM},
    MountRequest, NfsAddress, NfsEndpoint, OwnMount, StuckMount,
};
use std::{
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};

/// Connections that the server may refuse before a test fails.
const CONNECTS_MAX: usize = 10;

/// A file that a program has written, but the kernel has not sent yet.
#[derive(Debug, Clone)]
pub struct DirtyFile {
    pub workspace: String,
    pub name: String,
    pub content: Vec<u8>,
}

/// A write to a file that is there, which a program makes once so many write-backs have ended.
#[derive(Debug, Clone)]
struct LateWrite {
    write_backs: usize,
    path: String,
    content: Vec<u8>,
}

/// A write to an open file that the kernel has not sent yet.
#[derive(Debug, Clone)]
struct DirtyPages {
    file: Vec<u8>,
    offset: u64,
    content: Vec<u8>,
}

/// What a mount of one Space looks like to its host.
#[derive(Debug, Clone)]
pub struct Mounted {
    pub address: NfsAddress,
    pub token: String,
    pub root: Vec<u8>,
}

#[derive(Default)]
struct Host {
    mounted: Option<Mounted>,
    dirty: Vec<DirtyFile>,
    late: Vec<LateWrite>,
    pages: Vec<DirtyPages>,
    /// Status that each write to an open file has got.
    answers: Vec<u32>,
    busy: bool,
    refuse_mount: bool,
    refuse_force: bool,
    /// Answers to the next questions whether the host can mount. After them it can.
    support: Vec<MountSupport>,
    trials: usize,
    log: Vec<&'static str>,
}

/// Mounts of one simulated host, which serves one Space at a time.
#[derive(Default)]
pub struct FakeMounts {
    host: Mutex<Host>,
    /// Whether a daemon that ended without unmounting has left its mount.
    left: AtomicBool,
    refuse_pages: AtomicBool,
    /// Write-backs that wait for each other and then all hear of a refusal.
    told: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// Held by a test to keep a trial whether the host can mount from ending.
    pub trying: tokio::sync::Mutex<()>,
    /// Held by a test to keep a write-back from beginning.
    pub writing_back: tokio::sync::Mutex<()>,
    /// Held by a test to keep an unmount from ending.
    pub unmounting: tokio::sync::Mutex<()>,
}

impl FakeMounts {
    fn host(&self) -> MutexGuard<'_, Host> {
        self.host.lock().unwrap()
    }

    /// Answer the next questions whether the host can mount with `answers`.
    pub fn will_support(&self, answers: impl IntoIterator<Item = MountSupport>) {
        self.host().support = answers.into_iter().collect();
    }

    /// How often it was tried whether the host can mount.
    pub fn trials(&self) -> usize {
        self.host().trials
    }

    pub fn mounted(&self) -> Option<Mounted> {
        self.host().mounted.clone()
    }

    /// Let a program write a file whose pages stay in the kernel's cache.
    pub fn leave_dirty(&self, workspace: &str, name: &str, content: &[u8]) {
        self.host().dirty.push(DirtyFile {
            workspace: workspace.into(),
            name: name.into(),
            content: content.into(),
        });
    }

    /// Let a program write to the open file at `path`, which begins with the name of a workspace,
    /// as soon as `write_backs` more of them have ended. The next one after those sends it.
    pub fn write_late(&self, write_backs: usize, path: &str, content: &[u8]) {
        assert!(write_backs > 0);
        self.host().late.push(LateWrite {
            write_backs,
            path: path.into(),
            content: content.into(),
        });
    }

    /// Status that each write to an open file has got since the last call.
    pub fn take_answers(&self) -> Vec<u32> {
        std::mem::take(&mut self.host().answers)
    }

    /// Send what programs have written to open files. Linux then says whether some of it was
    /// refused, and macOS never does.
    async fn send_pages(&self) -> WrittenBack {
        let pages = std::mem::take(&mut self.host().pages);
        if pages.is_empty() {
            return WrittenBack::Stored;
        }
        let mut is_refused = false;
        let (mut client, _) = self.client().await;
        for page in pages {
            let sent = client.write_file(&page.file, page.offset, &page.content);
            let (stat, _) = sent.await;
            is_refused |= stat != 0;
            self.host().answers.push(stat);
        }
        if is_refused && cfg!(target_os = "linux") {
            WrittenBack::PartlyRefused
        } else {
            WrittenBack::Stored
        }
    }

    /// Let a program write to the file at `path`, from the root of the Space, whose pages stay in
    /// the kernel's cache.
    pub async fn write_open(&self, path: &str, offset: u64, content: &[u8]) {
        let (mut client, mut file) = self.client().await;
        for name in path.split('/') {
            file = client.lookup(&file, name).await.1.unwrap();
        }
        let content = content.to_vec();
        self.host().pages.push(DirtyPages {
            file,
            offset,
            content,
        });
    }

    /// Do the late writes that are due. A program has their files open since before.
    async fn write_to_open_files(&self) {
        let mut late = std::mem::take(&mut self.host().late);
        for write in &mut late {
            write.write_backs -= 1;
        }
        let (due, later) = late.into_iter().partition(|write| write.write_backs == 0);
        self.host().late = later;
        let due: Vec<LateWrite> = due;
        for write in due {
            let path = format!("ws/{}", write.path);
            self.write_open(&path, 0, &write.content).await;
        }
    }

    /// Drop what the kernel has not sent, as it does when a mount is removed by force.
    pub fn forget_dirty(&self) {
        self.host().dirty.clear();
    }

    /// Whether a process has a file on the mount open.
    pub fn set_busy(&self, busy: bool) {
        self.host().busy = busy;
    }

    pub fn refuse_mount(&self, refuse: bool) {
        self.host().refuse_mount = refuse;
    }

    pub fn refuse_force(&self, refuse: bool) {
        self.host().refuse_force = refuse;
    }

    /// Whether the server refuses something in each write-back, as if a program went on writing
    /// to a read-only workspace.
    pub fn refuse_pages(&self, refuse: bool) {
        self.refuse_pages.store(refuse, Ordering::SeqCst);
    }

    /// Let the next `count` write-backs run at once, so that Linux tells each of them that something
    /// was refused.
    #[cfg(target_os = "linux")]
    pub fn tell_the_next(&self, count: usize) {
        *self.told.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(count)));
    }

    pub fn leave_mount(&self) {
        self.left.store(true, Ordering::SeqCst);
    }

    /// Commands run since the last call.
    pub fn take_log(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.host().log)
    }

    /// Connect as the kernel does, and return the root handle too.
    pub async fn client(&self) -> (RpcClient, Vec<u8>) {
        let mounted = self.mounted().unwrap();
        (connected(&mounted.address).await, mounted.root)
    }
}

/// Connect again, as the kernel does, if the server closes the connection: it has to find out in
/// time who connects, which it cannot on a machine with far too much to do.
async fn connected(address: &NfsAddress) -> RpcClient {
    for _ in 0..CONNECTS_MAX {
        let mut client = RpcClient::connect(address).await;
        let answer = client.exchange(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
        if answer.is_some() {
            return client;
        }
    }
    panic!("the server has closed {CONNECTS_MAX} connections");
}

fn failure(message: &str) -> SpaceError {
    SpaceError::Io(io::Error::other(message.to_owned()))
}

#[async_trait]
impl OsMounts for FakeMounts {
    fn endpoint(&self, run_dir: &Path, space: &SpaceName) -> Result<NfsEndpoint> {
        SystemMounts.endpoint(run_dir, space)
    }

    async fn mount_support(&self, _run_dir: &Path, _space: &SpaceName) -> MountSupport {
        self.host().trials += 1;
        let _ended = self.trying.lock().await;
        let mut host = self.host();
        if host.support.is_empty() {
            return MountSupport::Yes;
        }
        host.support.remove(0)
    }

    async fn is_left_mounted(&self, _space: &SpaceName, _mountpoint: &Path) -> bool {
        self.left.load(Ordering::SeqCst)
    }

    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()> {
        self.host().log.push("mount");
        if self.host().refuse_mount {
            return Err(failure("mount refused"));
        }
        let mut client = connected(address).await;
        let path = format!("/{}/{}", request.space, request.token);
        let (stat, root) = client.mnt(&path).await;
        assert_eq!(stat, 0);
        // The server gives nothing away before the command has ended.
        let root = root.unwrap();
        assert_eq!(client.lookup(&root, "ws").await.0, 10_008);
        self.host().mounted = Some(Mounted {
            address: address.clone(),
            token: request.token.to_owned(),
            root,
        });
        Ok(())
    }

    async fn write_back(&self, _mountpoint: &Path) -> Result<WrittenBack> {
        self.host().log.push("write back");
        let told = self.told.lock().unwrap().clone();
        if let Some(all) = told {
            all.wait().await;
            self.send_pages().await;
            all.wait().await;
            *self.told.lock().unwrap() = None;
            return Ok(WrittenBack::PartlyRefused);
        }
        let _begun = self.writing_back.lock().await;
        let sent = self.send_pages().await;
        self.write_to_open_files().await;
        let dirty = std::mem::take(&mut self.host().dirty);
        let written = if self.refuse_pages.load(Ordering::SeqCst) {
            WrittenBack::PartlyRefused
        } else {
            sent
        };
        if dirty.is_empty() {
            return Ok(written);
        }
        let (mut client, root) = self.client().await;
        let workspaces = client.lookup(&root, "ws").await.1.unwrap();
        for file in dirty {
            let dir = client.lookup(&workspaces, &file.workspace).await.1.unwrap();
            let (stat, handle) = client.create_unchecked(&dir, &file.name).await;
            assert_eq!(stat, 0, "{file:?} was refused");
            let stored = client.write_file(&handle.unwrap(), 0, &file.content).await;
            assert_eq!(stored.0, 0, "{file:?} was refused");
        }
        Ok(written)
    }

    async fn unmount(&self, _mountpoint: &Path, limit: Duration) -> Result<()> {
        assert!(!limit.is_zero());
        self.host().log.push("unmount");
        let ended = tokio::time::timeout(limit, self.unmounting.lock()).await;
        let _ended = ended.map_err(|_| failure("the unmount was stopped"))?;
        let mut host = self.host();
        if host.busy {
            let busy = io::Error::new(io::ErrorKind::ResourceBusy, "the mountpoint is busy");
            return Err(SpaceError::Io(busy));
        }
        host.mounted = None;
        self.left.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn force_unmount(
        &self,
        mount: OwnMount<'_>,
        limit: Duration,
    ) -> Result<Option<StuckMount>> {
        assert!(!limit.is_zero());
        self.host().log.push("force");
        let _ended = self.unmounting.lock().await;
        let mut host = self.host();
        if host.refuse_force {
            return Err(failure("force refused"));
        }
        // The daemon names its server while it has one, so that no other mount is removed.
        let mounted = host.mounted.take();
        let is_left = self.left.swap(false, Ordering::SeqCst);
        match mount.token {
            Some(token) => assert_eq!(mounted.unwrap().token, token),
            None => assert!(
                is_left,
                "a mount without a server is one of an earlier daemon"
            ),
        }
        Ok(None)
    }
}
