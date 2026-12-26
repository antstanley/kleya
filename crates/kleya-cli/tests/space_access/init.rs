//! `kleya space init` never replaces what a host has of a Space.

use super::{Bench, Fate, Machine, Out, ROTATE};
use space_core::{crypto::s3_keys, model::SpaceConfig, ports::ObjectStore as _};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// `init` that run at the same time.
const RACERS: usize = 8;

const AGAIN: [&str; 4] = ["init", "alpha", "--bucket", "alpha-bucket"];

/// Every file of the machine's Spaces with its content.
fn files(machine: &Machine) -> BTreeMap<String, Vec<u8>> {
    let Ok(entries) = fs::read_dir(machine.path("spaces")) else {
        return BTreeMap::new();
    };
    let entries = entries.map(|entry| {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        (name, fs::read(entry.path()).unwrap())
    });
    entries.collect()
}

/// Count the workers that start from now on.
fn count_workers(bench: &Bench, fate: Fate) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    bench.before_each(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        async move { fate }
    });
    count
}

#[track_caller]
fn assert_refused(out: Out) {
    let out = out.exits(2);
    assert!(
        out.stderr.contains("already has a Space 'alpha'"),
        "{out:#?}"
    );
    assert_eq!(out.stdout, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_init_changes_nothing_whatever_its_options() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    // Saves the access record beside the other two files.
    machine.run(&ROTATE).await.exits(0);
    let before = files(machine);
    let names: Vec<_> = before.keys().map(String::as_str).collect();
    assert_eq!(names, ["alpha.access", "alpha.json", "alpha.key"]);
    let key = s3_keys::manifest();
    let manifest = bench.disk.get(key).await.unwrap().unwrap().bytes;
    let workers = count_workers(&bench, Fate::Answer);

    let all: [&[&str]; 5] = [
        &[],
        &["--prefix", "elsewhere"],
        &["--key-store", "macos-keychain"],
        &["--key-store", "op", "--key-selector", "op://vault/item"],
        &["--author-name", "without an address"],
    ];
    for options in all {
        let out = machine.run(&[&AGAIN[..], options].concat()).await;
        assert!(out.stderr.contains("kleya space mount alpha"), "{out:#?}");
        assert_refused(out);
        assert_eq!(files(machine), before);
    }
    assert_eq!(workers.load(Ordering::SeqCst), 0);
    let stored = bench.disk.get(key).await.unwrap().unwrap().bytes;
    assert_eq!(stored, manifest);
    // The owner still opens the Space.
    machine.run(&["members", "alpha"]).await.exits(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_file_alone_is_enough_to_refuse() {
    let bench = Bench::new().await;
    bench.machine.run(&ROTATE).await.exits(0);
    let whole = files(&bench.machine);
    let workers = count_workers(&bench, Fate::Answer);
    for (name, content) in whole {
        let machine = bench.new_host();
        let path = machine.path(&format!("spaces/{name}"));
        fs::write(&path, &content).unwrap();
        assert_refused(machine.run(&AGAIN).await);
        assert_eq!(files(&machine), BTreeMap::from([(name, content)]));

        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(machine.path("nowhere"), &path).unwrap();
        assert_refused(machine.run(&AGAIN).await);
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        assert!(!machine.path("nowhere").exists());
    }
    assert_eq!(workers.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn of_many_init_at_once_one_creates_the_space() {
    let bench = Bench::new().await;
    let machine = bench.new_host();
    let workers = count_workers(&bench, Fate::Answer);
    // Without the manifest of the bench, the one that goes on also succeeds in the bucket.
    bench.disk.delete(s3_keys::manifest()).await.unwrap();
    let racers: Vec<_> = (0..RACERS)
        .map(|_| machine.command(&AGAIN).spawn().unwrap())
        .collect();
    let mut created = Vec::new();
    for racer in racers {
        let out = super::bench::finish(racer).await;
        if out.code == Some(0) {
            created.push(out.stdout);
        } else {
            assert_refused(out);
        }
    }
    assert_eq!(created.len(), 1, "{created:?}");
    assert_eq!(workers.load(Ordering::SeqCst), 1);

    let left = files(&machine);
    let names: Vec<_> = left.keys().map(String::as_str).collect();
    assert_eq!(names, ["alpha.json", "alpha.key"]);
    let config: SpaceConfig = serde_json::from_slice(&left["alpha.json"]).unwrap();
    assert!(
        created[0].contains(&config.space_id.to_hex()),
        "{created:?}"
    );
    // The key belongs to the configuration, and the manifest to both.
    machine.run(&["members", "alpha"]).await.exits(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_init_cannot_write_to_leaves_the_name_free() {
    let bench = Bench::new().await;
    let machine = bench.new_host();
    let stores = [
        &["--key-store", "windows-credential-manager"][..],
        &["--key-store", "op", "--key-selector", "op://vault/item"],
    ];
    for options in stores {
        let out = machine.run(&[&AGAIN[..], options].concat()).await.exits(2);
        assert!(out.stderr.contains("--key-store file"), "{out:#?}");
        assert_eq!(files(&machine), BTreeMap::new());

        // It is refused before the first file: here no file can be created.
        let set = |mode| {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(machine.path("spaces"), mode).unwrap();
        };
        set(0o500);
        let out = machine.run(&[&AGAIN[..], options].concat()).await;
        set(0o700);
        let out = out.exits(2);
        assert!(out.stderr.contains("--key-store file"), "{out:#?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_failed_upload_the_key_is_kept_and_the_way_on_is_named() {
    let bench = Bench::new().await;
    bench.disk.delete(s3_keys::manifest()).await.unwrap();
    // The manifest is not stored, or it is and the answer is lost.
    for (fate, is_stored) in [(Fate::Offline, false), (Fate::LoseAnswer, true)] {
        let machine = bench.new_host();
        bench.once("init", fate);
        let out = machine.run(&AGAIN).await.exits(74);
        for wanted in ["alpha.json'", "alpha.key'", "do not delete them"] {
            assert!(out.stderr.contains(wanted), "{out:#?}");
        }
        let key = s3_keys::manifest();
        assert_eq!(bench.disk.get(key).await.unwrap().is_some(), is_stored);

        let kept = files(&machine);
        assert_eq!(kept.len(), 2);
        assert_refused(machine.run(&AGAIN).await);
        assert_eq!(files(&machine), kept);
        if is_stored {
            machine.run(&["members", "alpha"]).await.exits(0);
        } else {
            move_away(&machine);
            machine.run(&AGAIN).await.exits(0);
            bench.disk.delete(key).await.unwrap();
        }
    }
}

fn move_away(machine: &Machine) {
    fs::create_dir(machine.path("kept")).unwrap();
    for name in ["alpha.json", "alpha.key"] {
        let (from, to) = (format!("spaces/{name}"), format!("kept/{name}"));
        fs::rename(machine.path(&from), machine.path(&to)).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prefix_that_holds_another_space_is_refused_and_not_changed() {
    let bench = Bench::new().await;
    let key = s3_keys::manifest();
    let manifest = bench.disk.get(key).await.unwrap().unwrap().bytes;
    let machine = bench.new_host();
    let out = machine.run(&AGAIN).await.exits(2);
    assert!(out.stderr.contains("already exists"), "{out:#?}");
    assert!(out.stderr.contains("do not delete them"), "{out:#?}");
    let stored = bench.disk.get(key).await.unwrap().unwrap().bytes;
    assert_eq!(stored, manifest);
    bench.machine.run(&["members", "alpha"]).await.exits(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_kleya_spaced_it_says_that_the_bucket_is_empty_and_how_to_go_on() {
    let bench = Bench::new().await;
    bench.disk.delete(s3_keys::manifest()).await.unwrap();
    let machine = bench.new_host();
    let usable = fs::read_to_string(machine.path("config.toml")).unwrap();
    let empty = machine.path("empty-bin");
    fs::create_dir(&empty).unwrap();
    fs::set_permissions(&empty, fs::Permissions::from_mode(0o700)).unwrap();
    let without = format!("[capabilities]\nbin_dir = \"{}\"\n", empty.display());
    fs::write(machine.path("config.toml"), without).unwrap();

    let out = machine.run(&AGAIN).await.exits(0);
    assert!(out.stdout.contains("initialized space 'alpha'"), "{out:#?}");
    let wanted = [
        "nothing is in the bucket",
        "kleya cap enable spaces",
        "alpha.key'",
    ];
    for wanted in wanted {
        assert!(out.stderr.contains(wanted), "{out:#?}");
    }

    // The way on that it names.
    fs::write(machine.path("config.toml"), usable).unwrap();
    move_away(&machine);
    let out = machine.run(&AGAIN).await.exits(0);
    assert_eq!(out.stderr, "");
    let stored = bench.disk.get(s3_keys::manifest()).await.unwrap();
    assert!(stored.is_some());
}
