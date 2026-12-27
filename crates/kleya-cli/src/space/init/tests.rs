use super::*;
use kleya_core::sources::SessionSources;
use std::os::unix::fs::symlink;

fn space(name: &str) -> (SpaceConfig, KeyEnvelope) {
    let root = HybridSigningKeyPair::generate().unwrap();
    let config = SpaceConfig {
        space_name: SpaceName::new(name).unwrap(),
        space_id: root.space_id(),
        bucket: "my-bucket".into(),
        prefix: String::new(),
        endpoint_url: None,
        region: None,
        key_store: KeyStoreKind::File,
        key_selector: None,
        cache_max_gib: 20,
        commit_signing: true,
        credential_sources: SessionSources::new(),
        author_template: None,
        hydration: None,
        host_files: None,
    };
    (config, root.to_key_envelope(&[0x42; 32]))
}

/// The refusal that `result` must be, with its exit code checked.
#[track_caller]
fn refusal(result: Result<()>) -> String {
    let refused = result.unwrap_err();
    assert_eq!(crate::exit_code::code_for(&refused), 2, "{refused}");
    refused.to_string()
}

#[test]
fn each_file_alone_is_a_space_that_this_host_has() {
    let name = SpaceName::new("alpha").unwrap();
    for file in ["alpha.json", "alpha.key", "alpha.access"] {
        for dangles in [false, true] {
            let tmp = tempfile::tempdir_in("/tmp").unwrap();
            let path = tmp.path().join(file);
            if dangles {
                symlink(tmp.path().join("nowhere"), &path).unwrap();
            } else {
                fs::write(&path, b"").unwrap();
            }
            let said = refusal(refuse_existing(tmp.path(), &name, None));
            assert!(said.contains(&format!("'{}'", path.display())), "{said}");
        }
    }
}

#[test]
fn files_of_other_spaces_do_not_count() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    for file in ["alpha-2.json", "alph.key", "alpha.json.old", "alpha"] {
        fs::write(tmp.path().join(file), b"").unwrap();
    }
    let name = SpaceName::new("alpha").unwrap();
    refuse_existing(tmp.path(), &name, None).unwrap();
}

#[test]
fn a_name_that_cannot_be_looked_at_is_not_taken_for_free() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let not_a_dir = tmp.path().join("file");
    fs::write(&not_a_dir, b"").unwrap();
    let name = SpaceName::new("alpha").unwrap();
    let failure = refuse_existing(&not_a_dir, &name, None).unwrap_err();
    assert_eq!(crate::exit_code::code_for(&failure), 74);
    assert!(failure.to_string().contains("alpha.json"), "{failure}");
}

#[test]
fn the_advice_fits_what_is_left_of_the_space() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (config, envelope) = space("alpha");
    let name = &config.space_name;
    create_in(tmp.path(), &config, &envelope, None).unwrap();
    let whole = refusal(refuse_existing(tmp.path(), name, None));
    for wanted in ["kleya space mount alpha.", "alpha.json'", "another name"] {
        assert!(whole.contains(wanted), "{whole}");
    }
    // Its line for `store_dir` counts for the mount too.
    let with_file = refusal(refuse_existing(tmp.path(), name, Some("my.toml")));
    let mount = "run: kleya space mount alpha --config my.toml. ";
    assert!(with_file.contains(mount), "{with_file}");

    let (path, key) = (config_path(tmp.path(), name), key_path(tmp.path(), name));
    fs::rename(&key, tmp.path().join("kept")).unwrap();
    let keyless = refusal(refuse_existing(tmp.path(), name, None));
    assert!(keyless.contains("root key is not in '"), "{keyless}");
    assert!(keyless.contains("was interrupted"), "{keyless}");

    fs::rename(tmp.path().join("kept"), &key).unwrap();
    fs::remove_file(&path).unwrap();
    let unconfigured = refusal(refuse_existing(tmp.path(), name, None));
    assert!(
        unconfigured.contains("do not delete a key"),
        "{unconfigured}"
    );
}

#[test]
fn a_config_whose_key_is_kept_elsewhere_does_not_lack_one() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (mut config, _) = space("alpha");
    config.key_store = KeyStoreKind::Op;
    config.key_selector = Some("op://vault/item/field".into());
    let bytes = serde_json::to_vec(&config).unwrap();
    fs::write(config_path(tmp.path(), &config.space_name), bytes).unwrap();
    let said = refusal(refuse_existing(tmp.path(), &config.space_name, None));
    assert!(said.contains("kleya space mount alpha"), "{said}");
    assert!(!said.contains("missing"), "{said}");
}

/// Both `init` have looked before either of them created anything.
#[test]
fn the_second_of_two_that_saw_a_free_name_replaces_nothing() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let ((first, first_key), (second, second_key)) = (space("alpha"), space("alpha"));
    create_in(tmp.path(), &first, &first_key, None).unwrap();
    let read = |path: PathBuf| fs::read(path).unwrap();
    let name = &first.space_name;
    let before = [
        read(config_path(tmp.path(), name)),
        read(key_path(tmp.path(), name)),
    ];
    let said = refusal(create_in(tmp.path(), &second, &second_key, None));
    assert!(said.contains("already has a Space 'alpha'"), "{said}");
    let after = [
        read(config_path(tmp.path(), name)),
        read(key_path(tmp.path(), name)),
    ];
    assert_eq!(before, after);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[test]
fn a_key_that_appears_in_between_is_kept_and_the_configuration_goes() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (config, envelope) = space("alpha");
    let key = key_path(tmp.path(), &config.space_name);
    symlink(tmp.path().join("nowhere"), &key).unwrap();
    let said = refusal(create_in(tmp.path(), &config, &envelope, None));
    assert!(said.contains("alpha.key'"), "{said}");
    assert!(fs::symlink_metadata(&key).unwrap().is_symlink());
    fs::remove_file(&key).unwrap();

    fs::write(&key, b"the only key").unwrap();
    refusal(create_in(tmp.path(), &config, &envelope, None));
    assert_eq!(fs::read(&key).unwrap(), b"the only key");
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn only_stores_that_init_can_write_to_are_accepted() {
    check_key_store(KeyStoreKind::File).unwrap();
    let keychain = check_key_store(KeyStoreKind::MacosKeychain);
    assert_eq!(keychain.is_ok(), cfg!(target_os = "macos"));
    for store in [KeyStoreKind::Op, KeyStoreKind::WindowsCredentialManager] {
        let said = refusal(check_key_store(store));
        assert!(said.contains("--key-store file"), "{said}");
    }
}

#[test]
fn a_keychain_that_cannot_be_searched_is_not_taken_for_empty() {
    let read = |found| read_keychain_search("dev.kleya.space.alpha", found);
    assert!(read(Ok(1)).unwrap());
    assert!(!read(Ok(0)).unwrap());
    for none in [ERR_SEC_ITEM_NOT_FOUND, ERR_SEC_NO_DEFAULT_KEYCHAIN] {
        assert!(!read(Err(none)).unwrap());
    }
    // errSecInteractionNotAllowed
    let failure = read(Err(-25_308)).unwrap_err();
    assert_eq!(crate::exit_code::code_for(&failure), 74);
    assert!(failure.to_string().contains("-25308"), "{failure}");
}

#[test]
fn a_keychain_item_is_named_by_its_service() {
    let existing = Existing {
        config: None,
        key: None,
        access: None,
        keychain: Some(keychain_service(&SpaceName::new("alpha").unwrap())),
    };
    let listed = existing.listed();
    assert_eq!(
        listed,
        ["the keychain item of service 'dev.kleya.space.alpha'"]
    );
}

/// A directory that can be written to and not opened fails the last step, after the name exists.
fn unsynced(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o300)).unwrap();
    assert!(fs::File::open(dir).is_err(), "run this test without root");
}

fn readable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Another `init` on this host can use the key as soon as it has its name.
#[test]
fn a_key_that_has_its_name_is_not_removed_again() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (config, envelope) = space("alpha");
    unsynced(tmp.path());
    let created = create_key(tmp.path(), &config, &envelope);
    readable(tmp.path());
    created.unwrap();
    let key = fs::read(key_path(tmp.path(), &config.space_name)).unwrap();
    let stored: KeyEnvelope = serde_json::from_slice(&key).unwrap();
    assert_eq!(stored.space_id, config.space_id);
}

/// `kleya` recognizes the answer of an older `kleya-spaced` by its words.
#[test]
fn a_field_that_a_worker_does_not_know_is_refused_by_its_name() {
    let (config, _) = space("alpha");
    let root = HybridSigningKeyPair::generate().unwrap();
    let request = WorkerRequest::InitCheck {
        config: Box::new(config),
        subkeys: Box::new(first_keys((&root, &[0x42; 32]))),
        is_repeat: false,
    };
    let mut request = serde_json::to_value(&request).unwrap();
    request["is_newer"] = true.into();
    let refused = serde_json::from_value::<WorkerRequest>(request).unwrap_err();
    assert!(
        refused.to_string().contains("unknown field `is_newer`"),
        "{refused}"
    );
}

#[test]
fn files_that_may_not_be_on_the_disk_do_not_stay() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (config, envelope) = space("alpha");
    unsynced(tmp.path());
    let whole = create_in(tmp.path(), &config, &envelope, None);
    readable(tmp.path());
    assert_eq!(crate::exit_code::code_for(&whole.unwrap_err()), 74);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    // The name is free again.
    create_in(tmp.path(), &config, &envelope, None).unwrap();
}

#[test]
fn a_configuration_that_cannot_be_used_is_not_recommended() {
    let name = SpaceName::new("alpha").unwrap();
    let kinds: [fn(&Path); 3] = [
        |path| symlink("/nonexistent/alpha.json", path).unwrap(),
        |path| fs::create_dir(path).unwrap(),
        |path| fs::write(path, b"{}").unwrap(),
    ];
    for make in kinds {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        make(&config_path(tmp.path(), &name));
        let said = refusal(refuse_existing(tmp.path(), &name, None));
        assert!(said.contains("alpha.json' cannot be used"), "{said}");
        assert!(said.contains("do not delete a key"), "{said}");
        assert!(!said.contains("kleya space mount"), "{said}");
    }
}

#[test]
fn a_link_in_place_of_the_key_is_no_key() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (config, envelope) = space("alpha");
    let name = &config.space_name;
    create_in(tmp.path(), &config, &envelope, None).unwrap();
    let key = key_path(tmp.path(), name);
    fs::remove_file(&key).unwrap();
    symlink("/nonexistent/alpha.key", &key).unwrap();
    let said = refusal(refuse_existing(tmp.path(), name, None));
    assert!(said.contains("root key is not in '"), "{said}");
    assert!(!said.contains("kleya space mount"), "{said}");
}

#[test]
fn the_advice_knows_the_keychain() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (mut config, _) = space("alpha");
    config.key_store = KeyStoreKind::MacosKeychain;
    let name = &config.space_name;
    let path = config_path(tmp.path(), name);
    let service = keychain_service(name);
    let mut existing = Existing {
        config: Some(path.clone()),
        key: None,
        access: None,
        keychain: None,
    };
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let keyless = advice(tmp.path(), name, &existing, None);
    assert!(keyless.contains(&service), "{keyless}");
    assert!(!keyless.contains("kleya space mount"), "{keyless}");

    existing.keychain = Some(service);
    let whole = advice(tmp.path(), name, &existing, None);
    assert!(whole.contains("kleya space mount alpha"), "{whole}");

    // An item cannot be moved to another directory, so its name stays in use.
    existing.config = None;
    let unconfigured = advice(tmp.path(), name, &existing, None);
    assert!(
        unconfigured.contains("choose another name"),
        "{unconfigured}"
    );
    assert!(!unconfigured.contains("directory"), "{unconfigured}");
}

/// A worker that answers after `answer_after`, and whether `init` still waited for it.
async fn is_waited_for(answer_after: Duration) -> bool {
    let answer = async {
        tokio::time::sleep(answer_after).await;
        Ok(())
    };
    match in_time(answer).await {
        Ok(()) => true,
        Err(late) => {
            assert_eq!(crate::exit_code::code_for(&late), 74);
            assert!(late.to_string().contains("no answer within 60 s"), "{late}");
            false
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_worker_has_a_minute_to_answer() {
    let limit = INIT_WORKER_SECONDS * 1_000;
    assert!(is_waited_for(Duration::from_millis(limit - 1)).await);
    // At the limit itself the answer is there, and counts.
    assert!(is_waited_for(Duration::from_millis(limit)).await);
    assert!(!is_waited_for(Duration::from_millis(limit + 1)).await);
}

/// The clock runs on by itself while `init` has nothing to do but wait for the process.
#[tokio::test(start_paused = true)]
async fn a_worker_that_never_answers_is_given_up() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let silent = tmp.path().join("kleya-spaced");
    fs::write(&silent, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::set_permissions(&silent, fs::Permissions::from_mode(0o700)).unwrap();
    let (config, _) = space("alpha");
    let root = HybridSigningKeyPair::generate().unwrap();
    let request = WorkerRequest::InitCheck {
        config: Box::new(config),
        subkeys: Box::new(first_keys((&root, &[0x42; 32]))),
        is_repeat: false,
    };
    let begun = std::time::Instant::now();
    let late = ask(&silent, &request, &CancellationToken::new()).await;
    let late = late.unwrap_err().to_string();
    assert!(late.contains("no answer within 60 s"), "{late}");
    assert!(begun.elapsed() < Duration::from_secs(20));
}
