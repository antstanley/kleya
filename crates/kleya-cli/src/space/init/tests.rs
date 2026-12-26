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
            let said = refusal(refuse_existing(tmp.path(), &name));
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
    refuse_existing(tmp.path(), &name).unwrap();
}

#[test]
fn a_name_that_cannot_be_looked_at_is_not_taken_for_free() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let not_a_dir = tmp.path().join("file");
    fs::write(&not_a_dir, b"").unwrap();
    let name = SpaceName::new("alpha").unwrap();
    let failure = refuse_existing(&not_a_dir, &name).unwrap_err();
    assert_eq!(crate::exit_code::code_for(&failure), 74);
    assert!(failure.to_string().contains("alpha.json"), "{failure}");
}

#[test]
fn the_advice_fits_what_is_left_of_the_space() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (config, envelope) = space("alpha");
    let name = &config.space_name;
    create_in(tmp.path(), &config, &envelope).unwrap();
    let whole = refusal(refuse_existing(tmp.path(), name));
    for wanted in ["kleya space mount alpha", "alpha.json'", "another name"] {
        assert!(whole.contains(wanted), "{whole}");
    }

    let (path, key) = (config_path(tmp.path(), name), key_path(tmp.path(), name));
    fs::rename(&key, tmp.path().join("kept")).unwrap();
    let keyless = refusal(refuse_existing(tmp.path(), name));
    assert!(keyless.contains("alpha.key' is missing"), "{keyless}");
    assert!(keyless.contains("was interrupted"), "{keyless}");

    fs::rename(tmp.path().join("kept"), &key).unwrap();
    fs::remove_file(&path).unwrap();
    let unconfigured = refusal(refuse_existing(tmp.path(), name));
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
    let said = refusal(refuse_existing(tmp.path(), &config.space_name));
    assert!(said.contains("kleya space mount alpha"), "{said}");
    assert!(!said.contains("missing"), "{said}");
}

/// Both `init` have looked before either of them created anything.
#[test]
fn the_second_of_two_that_saw_a_free_name_replaces_nothing() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let ((first, first_key), (second, second_key)) = (space("alpha"), space("alpha"));
    create_in(tmp.path(), &first, &first_key).unwrap();
    let read = |path: PathBuf| fs::read(path).unwrap();
    let name = &first.space_name;
    let before = [
        read(config_path(tmp.path(), name)),
        read(key_path(tmp.path(), name)),
    ];
    let said = refusal(create_in(tmp.path(), &second, &second_key));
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
    let said = refusal(create_in(tmp.path(), &config, &envelope));
    assert!(said.contains("alpha.key'"), "{said}");
    assert!(fs::symlink_metadata(&key).unwrap().is_symlink());
    fs::remove_file(&key).unwrap();

    fs::write(&key, b"the only key").unwrap();
    refusal(create_in(tmp.path(), &config, &envelope));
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
