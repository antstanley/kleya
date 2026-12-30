//! What the daemon brings to a repository that programs use: objects and refs of other hosts.

use super::local_copy_support::{disk_dir, git_in, open_store, DiskDir};
use space_core::{
    model::{SpaceId, WorkspaceName},
    ports::SystemClock,
    shared::{Oid, RefName},
    SpaceError,
};
use space_daemon::{
    contributions::{
        apply::create_repository,
        tools::{Before, MountUse, RefEdit, RepoTools},
    },
    local_copy::{
        keeper::{LocalCopy, Placed},
        record::{create_root, new_record, write_record},
    },
};
use space_nfs::{SpaceVfs, Staged};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const LIMIT: Duration = Duration::from_secs(60);
const PACK: &str = "repo/.git/objects/pack";

/// A copy as a daemon has it, and another repository, from which commits come.
struct Kept {
    copy: Arc<LocalCopy>,
    vfs: Arc<SpaceVfs>,
    tools: RepoTools,
    elsewhere: PathBuf,
    dir: DiskDir,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_in(dir, args);
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {said}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn name(name: &str) -> RefName {
    RefName::new(name).unwrap()
}

fn oid(oid: &str) -> Oid {
    Oid::new(oid).unwrap()
}

impl Kept {
    /// A copy with an empty workspace.
    async fn new() -> Self {
        let kept = Self::unplaced();
        assert!(kept.copy.wants_repository() && !kept.copy.has_repository());
        kept.place().await;
        assert!(kept.copy.is_ready());
        kept
    }

    fn unplaced() -> Self {
        let dir = disk_dir();
        let id = space_core::model::Blake3Digest::hash(b"a Space").to_hex();
        let id: SpaceId = serde_json::from_value(serde_json::json!(id)).unwrap();
        let record = new_record(id, dir.path().join("copy")).unwrap();
        write_record(dir.path(), &record).unwrap();
        create_root(&record).unwrap();
        let vfs = Arc::new(open_store(dir.path()));
        create_repository(&vfs).unwrap();
        let workspace = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&workspace).unwrap();
        let in_use = Arc::new(MountUse::default());
        let tools = RepoTools::new(record.path.clone(), LIMIT, Arc::clone(&in_use));
        let clock = Arc::new(SystemClock);
        let space_dir = dir.path().to_path_buf();
        let copy = LocalCopy::new(record, space_dir, Arc::clone(&vfs), clock, in_use);
        assert!(copy.add([workspace]));
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        git(&elsewhere, &["init", "-q", "-b", "main"]);
        Self {
            copy,
            vfs,
            tools,
            elsewhere,
            dir,
        }
    }

    async fn place(&self) {
        let first = self.copy.place_next().await;
        assert!(matches!(first, Some(Placed::Repository)), "{first:?}");
        assert!(self.copy.has_repository() && !self.copy.is_ready());
        let second = self.copy.place_next().await;
        assert!(matches!(second, Some(Placed::Yes(_))), "{second:?}");
        assert!(self.copy.place_next().await.is_none());
    }

    fn repo(&self) -> PathBuf {
        self.at("repo/.git")
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join("copy").join(path)
    }

    /// A new commit elsewhere, with `text` in its file and message.
    fn commit(&self, text: &str) -> String {
        fs::write(self.elsewhere.join("file"), text).unwrap();
        git(&self.elsewhere, &["add", "file"]);
        git(&self.elsewhere, &["commit", "-q", "-m", text]);
        git(&self.elsewhere, &["rev-parse", "HEAD"])
    }

    /// Put every loose object from elsewhere into the store.
    fn store_objects(&self) {
        let objects = self.elsewhere.join(".git/objects");
        self.vfs
            .change_shared(|change| {
                for dir in fs::read_dir(&objects).unwrap() {
                    let dir = dir.unwrap();
                    let name = dir.file_name().into_string().unwrap();
                    if name.len() != 2 {
                        continue;
                    }
                    for file in fs::read_dir(dir.path()).unwrap() {
                        let file = file.unwrap();
                        let rest = file.file_name().into_string().unwrap();
                        let path = format!("repo/.git/objects/{name}/{rest}");
                        if change.exists(&path)? {
                            continue;
                        }
                        let content = Staged::local(0o444, fs::read(file.path()).unwrap());
                        change.adopt(&path, content)?;
                    }
                }
                Ok(Some(()))
            })
            .unwrap();
        self.copy.expect_objects();
    }

    /// Have the store show exactly `refs` of other hosts.
    fn store_refs(&self, refs: &[(&str, &str)]) {
        let shown = self.vfs.change_shared(|change| {
            change.remove("repo/.git/refs/remotes")?;
            change.remove("repo/.git/refs/space")?;
            for (name, oid) in refs {
                let content = format!("{oid}\n").into_bytes();
                let path = format!("repo/.git/{}", full_name(name));
                change.put(&path, Staged::local(0o644, content))?;
            }
            Ok(Some(()))
        });
        shown.unwrap();
    }

    async fn bring(&self) -> BTreeSet<RefName> {
        self.copy.bring_refs(&self.tools).await.unwrap()
    }

    /// Run a pass. Returns the first edit in each tree that has any.
    async fn pass(&self) -> Vec<String> {
        let report = self.copy.pass(LIMIT).await.unwrap();
        assert!(report.has_git_state);
        assert_eq!(report.problems.named(), []);
        report.edited.into_values().collect()
    }

    /// The refs of the daemon by the names that users type, as Git sees them.
    fn remotes(&self) -> Vec<String> {
        let format = "--format=%(refname) %(objectname)";
        let places = ["refs/remotes", "refs/space"];
        let listed = git(
            &self.repo(),
            &["for-each-ref", format, places[0], places[1]],
        );
        let short = |line: &str| {
            let (name, oid) = line.split_once(' ').unwrap();
            let place = if name.starts_with("refs/space/") {
                "refs/"
            } else {
                "refs/remotes/"
            };
            format!("{} {oid}", name.strip_prefix(place).unwrap())
        };
        listed.lines().map(short).collect()
    }
}

/// Where the daemon has a ref that is short for users.
fn full_name(name: &str) -> String {
    let is_shared = name.starts_with("space-shared/");
    format!("refs/{}{name}", if is_shared { "remotes/" } else { "" })
}

/// The same as Git lists them, in the order of their names.
fn shown(refs: &[(&str, &str)]) -> Vec<String> {
    let refs: BTreeMap<_, _> = refs.iter().copied().collect();
    let refs = refs.iter();
    refs.map(|(name, oid)| format!("{name} {oid}")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_of_others_come_to_the_disk_and_are_no_edits() {
    let kept = Kept::new().await;
    let first = kept.commit("one");
    kept.store_objects();
    let refs = [
        ("space/agent-1/main", &*first),
        ("space-shared/main", &first),
    ];
    kept.store_refs(&refs);
    assert!(kept.bring().await.is_empty());
    assert_eq!(kept.remotes(), shown(&refs));
    git(&kept.repo(), &["fsck", "--strict", "--connectivity-only"]);
    let log = git(&kept.repo(), &["log", "--format=%s", "space/agent-1/main"]);
    assert_eq!(log, "one");
    // Git deletes old objects that no ref leads to.
    let object = kept
        .repo()
        .join("objects")
        .join(&first[..2])
        .join(&first[2..]);
    let age = fs::metadata(&object).unwrap().modified().unwrap().elapsed();
    assert!(age.unwrap_or_default() < Duration::from_secs(3_600));
    let edits = kept.vfs.store().edits().unwrap();
    assert_eq!(kept.pass().await, [""; 0]);
    assert_eq!(kept.vfs.objects_not_on_disk().unwrap().len(), 0);
    assert_eq!(kept.vfs.store().edits().unwrap(), edits);

    // Refs move, go away, and make room for others.
    let second = kept.commit("two");
    kept.store_objects();
    let refs = [("space/agent-1", &*second)];
    kept.store_refs(&refs);
    assert!(kept.bring().await.is_empty());
    assert_eq!(kept.remotes(), shown(&refs));
    kept.store_refs(&[]);
    assert!(kept.bring().await.is_empty());
    assert_eq!(kept.remotes(), [""; 0]);
    assert!(!kept.at(".kleya/new").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_programs_do_to_the_refs_of_the_daemon_is_undone() {
    let kept = Kept::new().await;
    let first = kept.commit("one");
    let second = kept.commit("two");
    kept.store_objects();
    let refs = [
        ("space/agent-1/main", &*first),
        ("space/agent-1/x", &second),
        ("space-shared/main", &first),
    ];
    kept.store_refs(&refs);
    kept.bring().await;
    let repo = kept.repo();
    let run = |args: &[&str]| {
        git(&repo, args);
    };
    let main = "refs/space/agent-1/main";
    let changes: [&dyn Fn(); 8] = [
        &|| run(&["update-ref", main, &second]),
        &|| run(&["update-ref", "-d", "refs/space/agent-1/x"]),
        &|| run(&["update-ref", "refs/space/mine", &second]),
        &|| run(&["pack-refs", "--all"]),
        &|| {
            run(&["update-ref", "refs/space/more", &second]);
            run(&["pack-refs", "--all"]);
        },
        &|| {
            fs::remove_dir_all(repo.join("refs/remotes")).unwrap();
            fs::remove_dir_all(repo.join("refs/space")).unwrap();
        },
        // The place where contributions were shown before is not for programs either.
        &|| run(&["update-ref", "refs/remotes/space/agent-1/main", &second]),
        &|| {
            fs::create_dir_all(repo.join("refs/space/agent-1")).unwrap();
            fs::write(repo.join(main), "no ref").unwrap();
            fs::write(repo.join("refs/space/a b~c"), "nor this").unwrap();
        },
    ];
    for (number, change) in changes.into_iter().enumerate() {
        change();
        // A pass takes nothing of it over, whichever of the two comes first.
        kept.pass().await;
        assert!(kept.bring().await.is_empty(), "{number}");
        assert_eq!(kept.remotes(), shown(&refs), "{number}");
        kept.pass().await;
    }
    let signers = repo.join("kleya-space/allowed_signers");
    fs::create_dir_all(signers.parent().unwrap()).unwrap();
    fs::write(&signers, "somebody").unwrap();
    kept.bring().await;
    assert_eq!(fs::read(&signers).unwrap(), kept.vfs.allowed_signers());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_of_git_puts_the_refs_off() {
    let kept = Kept::new().await;
    let first = kept.commit("one");
    kept.store_objects();
    let refs = [("space/agent-1/main", &*first)];
    kept.store_refs(&refs);
    kept.bring().await;
    let second = kept.commit("two");
    kept.store_objects();
    let moved = [("space/agent-1/main", &*second)];
    kept.store_refs(&moved);
    let lock = kept.repo().join("refs/space/agent-1/main.lock");
    fs::write(&lock, "").unwrap();
    let failed = kept.copy.bring_refs(&kept.tools).await;
    assert!(
        matches!(failed, Err(SpaceError::Conflict { .. })),
        "{failed:?}"
    );
    assert_eq!(kept.remotes(), shown(&refs));
    assert!(lock.exists(), "the lock is that of a program");
    fs::remove_file(lock).unwrap();
    kept.bring().await;
    assert_eq!(kept.remotes(), shown(&moved));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ref_whose_commit_is_gone_is_named_and_holds_up_no_other() {
    let kept = Kept::new().await;
    let first = kept.commit("one");
    kept.store_objects();
    let gone = "1".repeat(40);
    let refs = [
        ("space/agent-1/main", &*first),
        ("space/agent-2/main", &gone),
    ];
    kept.store_refs(&refs);
    let lost = kept.bring().await;
    assert_eq!(lost, [name("refs/space/agent-2/main")].into());
    assert_eq!(kept.remotes(), shown(&refs[..1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_changes_only_from_what_it_was() {
    let kept = Kept::new().await;
    let (first, second) = (kept.commit("one"), kept.commit("two"));
    kept.store_objects();
    let edit = |before, to: Option<&str>| {
        [RefEdit {
            name: name("refs/heads/main"),
            before,
            to: to.map(oid),
        }]
    };
    let change = |edits: [RefEdit; 1], are_new| {
        let (copy, tools) = (Arc::clone(&kept.copy), kept.tools.clone());
        async move { copy.change_branches(&tools, &edits, are_new).await }
    };
    let main = || git(&kept.repo(), &["rev-parse", "refs/heads/main"]);
    let new = |to| edit(Before::Missing, Some(to));
    assert!(change(new(&first), true).await.unwrap());
    assert_eq!(main(), first);
    // It is there, and has another value.
    for edits in [
        new(&second),
        edit(Before::Is(oid(&second)), Some(&second)),
        edit(Before::Is(oid(&second)), None),
    ] {
        let refused = change(edits, true).await;
        assert!(
            matches!(refused, Err(SpaceError::Conflict { .. })),
            "{refused:?}"
        );
        assert_eq!(main(), first);
    }
    // Without a worktree, nothing can have it checked out.
    let moved = edit(Before::Is(oid(&first)), Some(&second));
    assert!(change(moved, false).await.unwrap());
    assert_eq!(main(), second);
    let dev = kept.at("ws/dev").display().to_string();
    git(&kept.repo(), &["worktree", "add", "-q", &dev, "main"]);
    let back = edit(Before::Is(oid(&second)), Some(&first));
    assert!(!change(back, false).await.unwrap());
    assert_eq!(main(), second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pack_comes_with_its_index_last_and_an_unfinished_one_goes() {
    let kept = Kept::new().await;
    let first = kept.commit("one");
    git(&kept.elsewhere, &["repack", "-adq"]);
    let from = kept.elsewhere.join(".git/objects/pack");
    let packs = fs::read_dir(&from).unwrap().map(|file| file.unwrap());
    let packs: Vec<_> = packs
        .map(|file| {
            (
                file.file_name().into_string().unwrap(),
                fs::read(file.path()).unwrap(),
            )
        })
        .collect();
    let stored = kept.vfs.change_shared(|change| {
        for (name, content) in &packs {
            let file = Staged::local(0o444, content.clone());
            change.adopt(&format!("{PACK}/{name}"), file)?;
        }
        Ok(Some(()))
    });
    stored.unwrap();
    kept.copy.expect_objects();
    let refs = [("space/agent-1/main", &*first)];
    kept.store_refs(&refs);
    assert!(kept.bring().await.is_empty());
    assert_eq!(kept.remotes(), shown(&refs));
    git(&kept.repo(), &["fsck", "--strict"]);

    let (_, pack) = packs
        .iter()
        .find(|(name, _)| Path::new(name).extension().unwrap() == "pack")
        .unwrap();
    let begin = pack[..100].to_vec();
    let unfinished = [
        // How much of the pack there is, and whether that is enough to know it by.
        ("tmp_pack_aaaaaa", &pack[..63], false),
        ("tmp_pack_bbbbbb", &pack[..64], true),
        ("tmp_pack_cccccc", &pack[..65], true),
        ("tmp_pack_dddddd", &pack[..], true),
        ("tmp_pack_eeeeee", &[7; 200], false),
        ("other_aaaaaa", &pack[..], false),
    ];
    for (name, content, _) in unfinished {
        fs::write(kept.at(PACK).join(name), content).unwrap();
    }
    kept.copy.drop_unfinished_packs(begin).await.unwrap();
    for (name, _, goes) in unfinished {
        assert_eq!(!kept.at(PACK).join(name).exists(), goes, "{name}");
    }
}

/// Git holds its own locks, so neither side loses a change or fails for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_changes_refs_while_the_daemon_writes_its_own() {
    const ROUNDS: usize = 1_000;
    // `git pack-refs` lists a ref first, and deletes its file later if that has the same value. A
    // ref that has changed twice in between, and is what it was, is lost until the next look.
    // So no value comes again soon.
    const COMMITS: usize = 50;
    let kept = Kept::new().await;
    let commits = (0..COMMITS).map(|number| kept.commit(&number.to_string()));
    let commits: Vec<String> = commits.collect();
    kept.store_objects();
    kept.store_refs(&[("space/agent-1/main", &commits[0])]);
    kept.bring().await;
    let is_done = Arc::new(AtomicBool::new(false));
    let program = {
        let (repo, is_done, commits) = (kept.repo(), Arc::clone(&is_done), commits.clone());
        std::thread::spawn(move || {
            let mut changes = 0;
            while !is_done.load(Ordering::SeqCst) {
                let branch = format!("refs/heads/b{}", changes % 7);
                let done = git_in(&repo, &["update-ref", &branch, &commits[changes % 2]]);
                let said = String::from_utf8_lossy(&done.stderr).into_owned();
                assert!(done.status.success(), "{changes}: {said}");
                if changes % 10 == 9 {
                    let packed = git_in(&repo, &["pack-refs", "--all"]);
                    let said = String::from_utf8_lossy(&packed.stderr).into_owned();
                    // It finds a ref of the daemon locked now and then, and leaves it.
                    assert!(packed.status.success() || said.contains("lock"), "{said}");
                }
                changes += 1;
            }
            changes
        })
    };
    let mut put_off = 0;
    for round in 0..ROUNDS {
        let commit = &commits[round % COMMITS];
        let refs = [
            ("space/agent-1/main", commit.as_str()),
            (
                if round % 3 == 0 {
                    "space/x"
                } else {
                    "space/x/y"
                },
                commit,
            ),
        ];
        kept.store_refs(&refs);
        loop {
            match kept.copy.bring_refs(&kept.tools).await {
                Ok(lost) => {
                    assert!(lost.is_empty());
                    break;
                }
                Err(SpaceError::Conflict { .. }) => put_off += 1,
                Err(err) => panic!("{round}: {err}"),
            }
            assert!(put_off < ROUNDS, "Git holds the lock all the time");
        }
        assert_eq!(kept.remotes(), shown(&refs), "{round}");
    }
    is_done.store(true, Ordering::SeqCst);
    let changes = tokio::task::spawn_blocking(|| program.join().unwrap());
    let changes = changes.await.unwrap();
    assert!(changes > ROUNDS / 10, "only {changes} changes");
    kept.pass().await;
    let last = git(&kept.repo(), &["for-each-ref", "refs/heads"]);
    assert_eq!(last.lines().count(), 7);
    git(&kept.repo(), &["fsck", "--connectivity-only"]);
}

/// `git gc` deletes a directory once it has packed all objects in it, also one that is about to
/// get another object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_of_objects_that_git_deletes_comes_back_with_the_next_object() {
    for passes_first in [true, false] {
        let kept = Kept::new().await;
        kept.commit("one");
        kept.store_objects();
        kept.bring().await;
        kept.pass().await;
        // Every directory in which a new object can be is on the disk before, and then gone.
        let objects = kept.repo().join("objects");
        let second = kept.commit("two");
        for dir in 0..=u8::MAX {
            fs::create_dir_all(objects.join(format!("{dir:02x}"))).unwrap();
        }
        kept.pass().await;
        for dir in 0..=u8::MAX {
            // Those with an object stay.
            let _ = fs::remove_dir(objects.join(format!("{dir:02x}")));
        }
        kept.store_objects();
        if passes_first {
            kept.pass().await;
        }
        let refs = [("space/agent-1/main", &*second)];
        kept.store_refs(&refs);
        assert!(kept.bring().await.is_empty(), "{passes_first}");
        assert_eq!(kept.remotes(), shown(&refs));
        git(&kept.repo(), &["fsck", "--strict", "--connectivity-only"]);
        kept.pass().await;
        assert_eq!(kept.vfs.objects_not_on_disk().unwrap().len(), 0);
        let log = git(&kept.repo(), &["log", "--format=%s", "space/agent-1/main"]);
        assert_eq!(log, "two\none", "nothing is lost in the store either");
    }
}

/// A program can put a file or a link where the daemon has a directory. Git would follow the link
/// and write outside the copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_in_the_place_of_a_directory_of_the_daemon_holds_it_up_or_leads_away() {
    let kept = Kept::new().await;
    let first = kept.commit("one");
    kept.store_objects();
    let refs = [
        ("space/agent-1/main", &*first),
        ("space-shared/main", &first),
    ];
    kept.store_refs(&refs);
    kept.bring().await;
    let (repo, outside) = (kept.repo(), kept.dir.path().join("outside"));
    fs::create_dir(&outside).unwrap();
    let remotes = repo.join("refs/remotes");
    let own = [
        repo.join("refs/space"),
        remotes.join("space-shared"),
        remotes.join("space"),
    ];
    let signers = repo.join("kleya-space");
    let clear = || {
        for dir in own.iter().chain([&signers]).filter(|dir| dir.exists()) {
            fs::remove_dir_all(dir).unwrap();
        }
    };
    let run = |args: &[&str]| {
        git(&repo, args);
    };
    let changes: [&dyn Fn(); 6] = [
        &|| {
            clear();
            for path in own.iter().chain([&signers]) {
                std::os::unix::fs::symlink(&outside, path).unwrap();
            }
        },
        &|| {
            clear();
            for path in own.iter().chain([&signers]) {
                fs::write(path, format!("{first}\n")).unwrap();
            }
        },
        &|| {
            clear();
            fs::create_dir_all(signers.join("allowed_signers/more")).unwrap();
        },
        &|| {
            run(&["update-ref", "-d", "refs/remotes/space-shared/main"]);
            run(&["update-ref", "refs/remotes/space-shared", &first]);
            run(&["pack-refs", "--all"]);
        },
        &|| {
            run(&["update-ref", "-d", "refs/space/agent-1/main"]);
            run(&["update-ref", "refs/space", &first]);
            run(&["pack-refs", "--all"]);
        },
        &|| {
            // Git has deleted the directory when it packed the refs.
            fs::create_dir_all(&own[0]).unwrap();
            fs::write(own[0].join("large"), vec![b'x'; 70_000_000]).unwrap();
        },
    ];
    for (number, change) in changes.into_iter().enumerate() {
        change();
        kept.pass().await;
        let brought = kept.copy.bring_refs(&kept.tools).await;
        assert!(brought.is_ok(), "{number}: {brought:?}");
        assert_eq!(kept.remotes(), shown(&refs), "{number}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{number}");
        let found = fs::read(signers.join("allowed_signers")).unwrap();
        assert_eq!(found, kept.vfs.allowed_signers(), "{number}");
        kept.pass().await;
    }

    // This directory is that of the user, so it stays as it is and is named.
    let away = kept.dir.path().join("away");
    fs::rename(&remotes, &away).unwrap();
    std::os::unix::fs::symlink(&outside, &remotes).unwrap();
    let refused = kept.copy.bring_refs(&kept.tools).await.unwrap_err();
    assert!(refused.to_string().contains("refs/remotes"), "{refused}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}
