//! `kleya space init` never replaces what a host has of a Space.

use super::{Bench, Fate, Machine, Out, Signal, ROTATE};
use space_core::{
    crypto::{s3_keys, HybridSigningKeyPair, SpaceDomainKeys},
    model::{KeyEnvelope, KeyId, LayoutName, SpaceConfig, VcsMode},
    ports::ObjectStore as _,
};
use space_daemon::records::read_manifest;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::sync::{Barrier, Notify};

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
        // A configuration and its key without an access record can be of an unfinished `init`.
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
async fn many_init_at_once_make_one_space() {
    let bench = Bench::new().await;
    let machine = bench.new_host();
    let uploads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&uploads);
    bench.before_each(move |turn| {
        counted.fetch_add(usize::from(turn.kind == "init"), Ordering::SeqCst);
        async { Fate::Answer }
    });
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
            continue;
        }
        let out = out.exits(2);
        let is_known = ["already has a Space 'alpha'", "space 'alpha' is complete"];
        assert!(
            is_known.iter().any(|said| out.stderr.contains(said)),
            "{out:#?}"
        );
        assert_eq!(out.stdout, "");
    }
    // One that comes while another has yet to store the manifest finishes the same Space.
    assert_ne!(created.len(), 0);
    assert!(uploads.load(Ordering::SeqCst) >= created.len());

    let left = files(&machine);
    let names: Vec<_> = left.keys().map(String::as_str).collect();
    assert_eq!(names, ["alpha.json", "alpha.key"]);
    let config: SpaceConfig = serde_json::from_slice(&left["alpha.json"]).unwrap();
    let id = config.space_id.to_hex();
    assert!(created.iter().all(|said| said.contains(&id)), "{created:?}");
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
async fn after_a_failed_upload_the_same_command_finishes_with_the_same_key() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    let options = [&AGAIN[..], &["--vcs", "git", "--cache-max-gib", "7"]].concat();
    bench.once("init", Fate::Offline);
    let out = machine.run(&options).await.exits(74);
    let said = "the manifest is not known to be in 's3://alpha-bucket/': ";
    assert!(out.stderr.contains(said), "{out:#?}");
    assert!(out
        .stderr
        .contains("The configuration and the root key stay"));
    assert_eq!(out.stdout, "");
    let config = machine.path("config.toml").display().to_string();
    let expected = [&options[..], &["--config", &config]].concat();
    let printed = printed_command(&out);
    assert_eq!(printed, expected);
    assert_eq!(bench.objects().await.len(), 0);

    // Until the store can be reached, nothing changes.
    let kept = files(&machine);
    assert_eq!(kept.len(), 2);
    bench.before_each(|_| async { Fate::Offline });
    let out = ends_without_a_change(&bench, &machine, &options, 74).await;
    assert!(out.stderr.contains("cannot tell what is in"), "{out:#?}");
    assert!(out
        .stderr
        .contains("s3:ListBucket and s3:GetObject for the bucket"));

    bench.clear();
    let printed: Vec<&str> = printed.iter().map(String::as_str).collect();
    let out = machine.run(&printed).await.exits(0);
    let finishing = "finishing space 'alpha' with the root key that is on this host";
    assert!(out.stderr.contains(finishing), "{out:#?}");
    assert!(out.stdout.starts_with("initialized space 'alpha'"));
    assert_eq!(files(&machine), kept);
    machine.run(&["members", "alpha"]).await.exits(0);
    assert_eq!(stored_vcs(&bench, &machine).await, VcsMode::Git);
}

/// The manifest is stored, and nobody has said so.
#[tokio::test(flavor = "multi_thread")]
async fn a_space_that_turns_out_to_be_complete_is_not_made_again() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    bench.once("init", Fate::LoseAnswer);
    machine.run(&AGAIN).await.exits(74);
    for options in [&[][..], &["--vcs", "jj"]] {
        let again = [&AGAIN[..], options].concat();
        let out = ends_without_a_change(&bench, &machine, &again, 2).await;
        let said = "space 'alpha' is complete. To use it, run: kleya space mount alpha --config ";
        assert!(out.stderr.contains(said), "{out:#?}");
    }
    assert_eq!(stored_vcs(&bench, &machine).await, VcsMode::Both);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_takes_vcs_as_given_and_no_other_option_against_the_file() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    bench.once("init", Fate::Offline);
    machine.run(&AGAIN).await.exits(74);
    let workers = count_workers(&bench, Fate::Answer);
    for option in [["--region", "eu-west-1"], ["--prefix", "elsewhere"]] {
        let again = [&AGAIN[..], &option].concat();
        let out = ends_without_a_change(&bench, &machine, &again, 2).await;
        assert!(out.stderr.contains(option[0]), "{out:#?}");
        assert!(out.stderr.contains("alpha.json'"), "{out:#?}");
    }
    assert_eq!(workers.load(Ordering::SeqCst), 0);
    let again = [&AGAIN[..], &["--vcs", "jj"]].concat();
    machine.run(&again).await.exits(0);
    assert_eq!(stored_vcs(&bench, &machine).await, VcsMode::Jj);
}

/// `vcs` in the manifest of the Space whose key `machine` has.
async fn stored_vcs(bench: &Bench, machine: &Machine) -> VcsMode {
    let files = files(machine);
    let config: SpaceConfig = serde_json::from_slice(&files["alpha.json"]).unwrap();
    let envelope: KeyEnvelope = serde_json::from_slice(&files["alpha.key"]).unwrap();
    let root = HybridSigningKeyPair::from_key_envelope(&envelope).unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&root.master_key, KeyId::FIRST);
    let stored = read_manifest(bench.disk.as_ref(), &keys, &config.space_id).await;
    stored.unwrap().unwrap().manifest.vcs
}

/// The bucket has lost the manifest of a Space that was used.
#[tokio::test(flavor = "multi_thread")]
async fn a_space_with_work_gets_a_manifest_again_unless_its_keys_have_changed() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    bench.lease(&member, "main", 1).await;
    bench.delete(s3_keys::manifest()).await;
    let owner = &bench.machine;
    let kept = files(owner);
    owner.run(&AGAIN).await.exits(0);
    assert_eq!(files(owner), kept);
    let out = ends_without_a_change(&bench, owner, &AGAIN, 2).await;
    assert!(out.stderr.contains("is complete"), "{out:#?}");

    // The record is on the host that has changed the keys, and in the bucket for the others.
    owner.run(&ROTATE).await.exits(0);
    let other = bench.other_machine();
    let out = ends_without_a_change(&bench, &other, &AGAIN, 2).await;
    assert!(out.stderr.contains("is complete"), "{out:#?}");
    bench.delete(s3_keys::manifest()).await;
    assert_refused(owner.run(&AGAIN).await);
    let out = ends_without_a_change(&bench, &other, &AGAIN, 2).await;
    let said = "has changed its keys since it was made, so init cannot store a manifest";
    assert!(out.stderr.contains(said), "{out:#?}");
    assert!(out.stderr.contains("kleya space mount alpha"));

    // One that is only held aside says the same.
    let record = bench.record().await.unwrap();
    let held = s3_keys::access_held(&record.key_id());
    bench.put(&held, record.encode().unwrap()).await;
    bench.lose_record().await;
    let out = ends_without_a_change(&bench, &other, &AGAIN, 2).await;
    assert!(out.stderr.contains(said), "{out:#?}");

    // A record of another root key says nothing about this Space.
    bench.delete(&held).await;
    bench
        .put(s3_keys::access(), b"of somebody else".to_vec())
        .await;
    let out = ends_without_a_change(&bench, &other, &AGAIN, 2).await;
    assert!(
        out.stderr.contains("another host has made a Space"),
        "{out:#?}"
    );
}

/// Keys, times and contents in the bucket, and the files of `machine`, stay as they are while
/// `init` ends with `code`. Returns what it says.
async fn ends_without_a_change(bench: &Bench, machine: &Machine, args: &[&str], code: i32) -> Out {
    let before = (bench.objects().await, files(machine));
    let out = machine.run(args).await.exits(code);
    assert_eq!((bench.objects().await, files(machine)), before);
    assert_eq!(out.stdout, "");
    out
}

/// The command that a message ends with, as `sh` reads it, without `kleya space`.
fn printed_command(out: &Out) -> Vec<String> {
    let (_, command) = out.stderr.rsplit_once("kleya space ").unwrap();
    let script = format!("set -- {}; printf '%s\\n' \"$@\"", command.trim_end());
    let mut sh = std::process::Command::new("sh");
    let said = sh.args(["-c", &script]).output().unwrap().stdout;
    let said = String::from_utf8(said).unwrap();
    said.lines().map(str::to_owned).collect()
}

async fn run_printed(machine: &Machine, out: &Out) -> Out {
    let command = printed_command(out);
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    machine.run(&command).await
}

#[tokio::test(flavor = "multi_thread")]
async fn anything_of_a_space_blocks_its_prefix_and_nothing_is_changed() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    for name in LayoutName::all() {
        let machine = bench.new_host();
        let name = name.as_str();
        let key = if name.ends_with('/') {
            format!("{name}x")
        } else {
            name.to_owned()
        };
        bench.put(&key, b"of somebody else".to_vec()).await;
        let out = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
        let said = format!("'s3://alpha-bucket/' is in use: it has '{name}'. Nothing was changed.");
        assert!(out.stderr.contains(&said), "{out:#?}");
        assert!(!out.stderr.contains("of somebody else"));
        bench.delete(&key).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_of_others_do_not_block_a_prefix() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let others = [
        "README",
        "manifest.sealed.bak",
        "work-2/manifest.sealed",
        "other/manifest.sealed",
        "leases",
    ];
    for key in others {
        bench.put(key, b"other".to_vec()).await;
    }
    let machine = bench.new_host();
    let out = machine.run(&AGAIN).await.exits(0);
    assert!(out.stdout.starts_with("initialized space 'alpha'"));
    assert_eq!(out.stderr, "");
    assert_eq!(bench.objects().await.len(), others.len() + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_that_a_refusal_proposes_has_every_option_of_the_user() {
    let bench = Bench::new().await;
    let machine = bench.new_host();
    let author = ["--author-name", "A 'B' C", "--author-email", "a@b.c"];
    let options = [
        &AGAIN[..],
        &["--prefix", "te am/x/", "--vcs", "jj"],
        &author,
    ]
    .concat();
    let out = ends_without_a_change(&bench, &machine, &options, 2).await;
    let said = "'s3://alpha-bucket/te am/x/' is in use: it has 'manifest.sealed'";
    assert!(out.stderr.contains(said), "{out:#?}");
    // The bucket of this test has no prefixes, so the command gets another refusal.
    let command = printed_command(&out);
    let prefix = &command[5];
    assert!(
        prefix.starts_with("te am/x-") && prefix.len() == 16,
        "{prefix}"
    );
    let config = machine.path("config.toml").display().to_string();
    let expected = [
        &AGAIN[..],
        &["--prefix", prefix, "--vcs", "jj"],
        &author,
        &["--config", &config],
    ];
    assert_eq!(command, expected.concat());

    bench.delete(s3_keys::manifest()).await;
    run_printed(&machine, &out).await.exits(0);
    let config: SpaceConfig = serde_json::from_slice(&files(&machine)["alpha.json"]).unwrap();
    assert_eq!(&config.prefix, prefix);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prefix_that_cannot_be_looked_at_is_not_taken_for_empty() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    for fate in [Fate::Offline, Fate::LoseAnswer] {
        let machine = bench.new_host();
        bench.once("init-check", fate);
        let options = [&AGAIN[..], &["--prefix", "work"]].concat();
        let out = ends_without_a_change(&bench, &machine, &options, 74).await;
        for wanted in [
            "cannot tell whether 's3://alpha-bucket/work/' is empty: ",
            "Nothing was changed",
            "s3:ListBucket for the prefix 'work/*'",
        ] {
            assert!(out.stderr.contains(wanted), "{out:#?}");
        }
        // Nothing is in the way of the same command.
        machine.run(&options).await.exits(0);
        bench.delete(s3_keys::manifest()).await;
    }
}

/// Both have found the prefix empty before either stores a manifest.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_hosts_at_once_one_makes_the_space_and_the_other_keeps_its_key() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let both = Arc::new(Barrier::new(2));
    bench.before_each(move |turn| {
        let both = Arc::clone(&both);
        async move {
            if turn.kind == "init" {
                both.wait().await;
            }
            Fate::Answer
        }
    });
    let hosts = [bench.new_host(), bench.new_host()];
    let (first, second) = tokio::join!(hosts[0].run(&AGAIN), hosts[1].run(&AGAIN));
    let codes = [first.code, second.code];
    let winner = codes.iter().position(|code| *code == Some(0)).unwrap();
    assert_eq!(codes[1 - winner], Some(2), "{first:#?} {second:#?}");
    for host in &hosts {
        let names: Vec<_> = files(host).into_keys().collect();
        assert_eq!(names, ["alpha.json", "alpha.key"]);
    }
    bench.clear();
    hosts[winner].run(&["members", "alpha"]).await.exits(0);

    // The other does what its message says, and also gets a Space with the key that it has.
    let (out, loser) = ([first, second], &hosts[1 - winner]);
    let out = &out[1 - winner];
    assert!(out
        .stderr
        .contains("another host has made a Space in 's3://alpha-bucket/'"));
    assert!(out.stderr.contains("alpha.key' stays"), "{out:#?}");
    let again = ends_without_a_change(&bench, loser, &AGAIN, 2).await;
    let said = |out: &Out| out.stderr.split_once("ERROR ").unwrap().1.to_owned();
    assert_eq!(said(&again), said(out));
    let (_, prefix) = out.stderr.split_once("alpha.json' to '").unwrap();
    let (prefix, _) = prefix.split_once('\'').unwrap();
    let path = loser.path("spaces/alpha.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["prefix"] = prefix.into();
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let edited = files(loser);
    // The bucket of this test has no prefixes, so the other prefix is one that was emptied.
    bench.delete(s3_keys::manifest()).await;
    run_printed(loser, out).await.exits(0);
    assert_eq!(files(loser), edited);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_kleya_spaced_nothing_is_made() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    let bin = machine.path("other-bin");
    fs::create_dir(&bin).unwrap();
    let set = |path: &std::path::Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    set(&bin, 0o700);
    let config = format!("[capabilities]\nbin_dir = \"{}\"\n", bin.display());
    fs::write(machine.path("config.toml"), config).unwrap();

    let enable = "kleya cap enable spaces";
    let out = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
    assert_eq!(out.stderr.matches(enable).count(), 1, "{out:#?}");

    // One that others can change is not run.
    let spaced = bin.join("kleya-spaced");
    fs::write(&spaced, "#!/bin/sh\nexit 1\n").unwrap();
    set(&spaced, 0o777);
    let out = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
    assert!(out.stderr.contains(enable), "{out:#?}");
    assert!(out.stderr.contains("world-writable"), "{out:#?}");

    // One of an earlier release does not know the request.
    let old = r#"{"kind":"error","code":"io","reason":"serialization: invalid WorkerRequest JSON: unknown variant `init-check`, expected one of `init`, `gc`"}"#;
    fs::write(
        &spaced,
        format!("#!/bin/sh\ncat > /dev/null\necho '{old}'\n"),
    )
    .unwrap();
    set(&spaced, 0o700);
    let out = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
    assert!(out.stderr.contains("kleya cap update spaces"), "{out:#?}");
}

/// One that can look at the bucket, but not finish an `init`, does not know the field.
#[tokio::test(flavor = "multi_thread")]
async fn a_repeat_needs_a_kleya_spaced_that_knows_repeats() {
    let bench = Bench::new().await;
    let machine = unfinished(&bench).await;
    let bin = machine.path("other-bin");
    fs::create_dir(&bin).unwrap();
    let spaced = bin.join("kleya-spaced");
    let old = r#"{"kind":"error","code":"io","reason":"serialization: invalid WorkerRequest JSON: unknown field `is_repeat`, expected `config` or `subkeys`"}"#;
    let script = format!("#!/bin/sh\ncat > /dev/null\necho '{old}'\n");
    fs::write(&spaced, script).unwrap();
    for path in [&bin, &spaced] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = format!("[capabilities]\nbin_dir = \"{}\"\n", bin.display());
    fs::write(machine.path("config.toml"), config).unwrap();
    let out = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
    assert!(out.stderr.contains("kleya cap update spaces"), "{out:#?}");
}

/// A machine with the configuration and the key of a Space of which nothing is in the bucket.
async fn unfinished(bench: &Bench) -> Machine {
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    bench.once("init", Fate::Offline);
    machine.run(&AGAIN).await.exits(74);
    assert_eq!(files(&machine).len(), 2);
    machine
}

/// The key of another Space, or one that others may read, never signs a manifest for this one.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_does_not_fit_the_configuration_finishes_nothing() {
    let bench = Bench::new().await;
    let machine = unfinished(&bench).await;
    let key = machine.path("spaces/alpha.key");
    let own = fs::read(&key).unwrap();
    let workers = count_workers(&bench, Fate::Answer);
    let set = |mode| fs::set_permissions(&key, fs::Permissions::from_mode(mode)).unwrap();

    fs::write(
        &key,
        fs::read(bench.machine.path("spaces/alpha.key")).unwrap(),
    )
    .unwrap();
    let foreign = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
    assert!(foreign.stderr.contains("that of another Space"));
    fs::write(&key, &own).unwrap();
    set(0o644);
    let shared = ends_without_a_change(&bench, &machine, &AGAIN, 2).await;
    assert!(shared.stderr.contains("owner-only"), "{shared:#?}");
    for out in [foreign, shared] {
        assert!(out.stderr.contains("Do not delete a key"), "{out:#?}");
    }
    assert_eq!(workers.load(Ordering::SeqCst), 0);
    set(0o600);
    machine.run(&AGAIN).await.exits(0);
}

/// Otherwise a crash of the host could leave a Space in the bucket whose key is lost.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_uploaded_before_the_key_is_known_to_be_on_the_disk() {
    let bench = Bench::new().await;
    let machine = unfinished(&bench).await;
    let kept = files(&machine);
    let set = |mode| {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(machine.path("spaces"), mode).unwrap();
    };
    // A directory that cannot be opened cannot be written to the disk.
    set(0o300);
    let out = machine.run(&AGAIN).await;
    set(0o700);
    let out = out.exits(74);
    assert!(out.stderr.contains("on the disk"), "{out:#?}");
    assert_eq!(out.stdout, "");
    assert_eq!(bench.objects().await.len(), 0);
    assert_eq!(files(&machine), kept);
    run_printed(&machine, &out).await.exits(0);
}

/// Keep the key of `machine` in 1Password, for which `op` stands in with `script`.
fn move_key_to_op(machine: &Machine, script: &str) {
    let path = machine.path("spaces/alpha.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["key_store"] = "op".into();
    config["key_selector"] = "op://vault/item/key".into();
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    fs::rename(machine.path("spaces/alpha.key"), machine.path("in-op")).unwrap();
    fs::create_dir(machine.path("tools")).unwrap();
    let op = machine.path("tools/op");
    fs::write(&op, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&op, fs::Permissions::from_mode(0o700)).unwrap();
}

async fn run_with_op(machine: &Machine, args: &[&str]) -> Out {
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", machine.path("tools").display());
    let mut command = machine.command(args);
    super::bench::finish(command.env("PATH", path).spawn().unwrap()).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_in_1password_finishes_its_space() {
    let bench = Bench::new().await;
    let machine = unfinished(&bench).await;
    let key = machine.path("in-op");
    let is_asked_for = "[ \"$1 $2\" = 'read op://vault/item/key' ]";
    let script = format!("{is_asked_for} && cat '{}'", key.display());
    move_key_to_op(&machine, &script);
    let kept = files(&machine);
    let out = run_with_op(&machine, &AGAIN).await.exits(0);
    assert!(out.stdout.starts_with("initialized space 'alpha'"));
    let out = run_with_op(&machine, &AGAIN).await.exits(2);
    assert!(out.stderr.contains("space 'alpha' is complete"), "{out:#?}");
    assert_eq!(files(&machine), kept);
}

/// Ctrl-C reaches `op` too, which then ends without the key.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_while_1password_asks_is_no_failure_of_it() {
    let bench = Bench::new().await;
    let machine = unfinished(&bench).await;
    move_key_to_op(&machine, "kill -INT $PPID; exit 1");
    let before = files(&machine);
    let out = run_with_op(&machine, &AGAIN).await.exits(130);
    assert!(out.stderr.contains("nothing was changed"), "{out:#?}");
    assert_eq!(files(&machine), before);
    assert_eq!(bench.objects().await.len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_look_leaves_nothing() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    let reached = Arc::new(Notify::new());
    let asked = Arc::clone(&reached);
    bench.before_each(move |turn| {
        assert_eq!(turn.kind, "init-check");
        asked.notify_one();
        std::future::pending()
    });
    let out = machine.stop(&AGAIN, Signal::INT, reached.notified()).await;
    let out = out.exits(130);
    assert!(out.stderr.contains("nothing was changed"), "{out:#?}");
    assert_eq!(files(&machine), BTreeMap::new());
    bench.clear();
    machine.run(&AGAIN).await.exits(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_upload_keeps_the_key_and_the_repeat_finishes() {
    let bench = Bench::new().await;
    bench.delete(s3_keys::manifest()).await;
    let machine = bench.new_host();
    let reached = Arc::new(Notify::new());
    let asked = Arc::clone(&reached);
    bench.before_each(move |turn| {
        let asked = Arc::clone(&asked);
        async move {
            if turn.kind == "init" {
                asked.notify_one();
                std::future::pending::<()>().await;
            }
            Fate::Answer
        }
    });
    let out = machine.stop(&AGAIN, Signal::INT, reached.notified()).await;
    let out = out.exits(130);
    assert!(out
        .stderr
        .contains("not known to be in 's3://alpha-bucket/': interrupted. "));
    assert!(out.stdout.is_empty() && !out.stderr.contains("nothing was changed"));
    let kept = files(&machine);
    let names: Vec<_> = files(&machine).into_keys().collect();
    assert_eq!(names, ["alpha.json", "alpha.key"]);
    bench.clear();
    run_printed(&machine, &out).await.exits(0);
    assert_eq!(files(&machine), kept);
}
