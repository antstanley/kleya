use super::*;
use crate::{
    limits::IPC_VERSION_V1,
    model::{SpaceIpcRequest, SpaceIpcResponse},
};

const NAME_BYTES_MAX: usize = FILE_NAME_BYTES_MAX;

fn entry(key: String) -> ArtifactEntry {
    ArtifactEntry {
        key,
        published: false,
    }
}

#[test]
fn a_key_is_a_relative_path_in_one_spelling() {
    for key in [
        "a",
        "ci/pr-42/coverage.tar.zst",
        "with space/\u{fc}\u{f1}\u{ee}/\u{1f600}",
        "line\nfeed",
        "-rf",
        "\\",
        "...",
        ".ws/agent-1/report.md",
    ] {
        assert!(validate_artifact_key(key).is_ok(), "{key:?}");
    }
    for key in [
        "", "/", "/a", "a/", "a//b", ".", "..", "./a", "a/.", "a/../b", "../a", "a\0b",
    ] {
        assert!(validate_artifact_key(key).is_err(), "{key:?}");
        assert!(validate_new_artifact_key(key).is_err(), "{key:?}");
    }
}

#[test]
fn a_key_has_a_greatest_length() {
    for (len, is_ok) in [
        (ARTIFACT_KEY_BYTES_MAX - 1, true),
        (ARTIFACT_KEY_BYTES_MAX, true),
        (ARTIFACT_KEY_BYTES_MAX + 1, false),
    ] {
        assert_eq!(
            validate_artifact_key(&"k".repeat(len)).is_ok(),
            is_ok,
            "{len}"
        );
    }
}

#[test]
fn a_name_in_a_new_key_has_a_greatest_length() {
    for (len, is_ok) in [
        (FILE_NAME_BYTES_MAX - 1, true),
        (FILE_NAME_BYTES_MAX, true),
        (FILE_NAME_BYTES_MAX + 1, false),
    ] {
        let name = "k".repeat(len);
        for key in [name.clone(), format!("a/{name}"), format!("{name}/a")] {
            assert_eq!(validate_new_artifact_key(&key).is_ok(), is_ok, "{len}");
        }
    }
}

#[test]
fn nobody_publishes_at_a_reserved_key() {
    for key in [
        ".ws",
        ".ws/agent-1/x",
        ".kleya-publish-x",
        "ci/.kleya-publish-x",
        ".nfs000000000000001200000003",
    ] {
        assert!(validate_artifact_key(key).is_ok(), "{key}");
        assert!(validate_new_artifact_key(key).is_err(), "{key}");
    }
    for key in [".wsx", "ci/.ws", ".ws2/x", ".kleya", ".nfs", "nfs"] {
        assert!(validate_new_artifact_key(key).is_ok(), "{key}");
    }
}

#[test]
fn a_path_in_artifacts_is_a_key_unless_the_file_is_transient() {
    assert_eq!(artifact_key("artifacts/ci/x"), Some("ci/x"));
    for path in [
        "artifacts",
        "artifacts/",
        "artifactsx/y",
        "ws/main/artifacts/x",
        "artifacts/.kleya-publish-Ab3",
        "artifacts/.kleya-publish-Ab3/x",
        "artifacts//x",
        // What Linux and macOS call an open file that is removed.
        "artifacts/ci/.nfs000000000000001200000003",
        "artifacts/.nfs.20051104.4a1b",
    ] {
        assert_eq!(artifact_key(path), None, "{path}");
    }
    for name in [".nfs", ".nfs-notes", ".nfs0123456789a", ".nfsabcdefabcdeg"] {
        assert!(!is_transient(name), "{name}");
    }
    assert!(is_transient(".nfs0123456789ab"));
}

#[test]
fn a_page_ends_before_the_first_file_without_room() {
    let of = |index: usize, len: usize| entry(format!("{index:04}{}", "k".repeat(len - 4)));
    let each = entry_bytes(&of(0, NAME_BYTES_MAX));
    let fit = ARTIFACT_PAGE_BYTES_MAX / each;
    let mut page = ArtifactPage::default();
    for index in 0..fit {
        assert!(page.push(of(index, NAME_BYTES_MAX)), "{index} of {fit}");
    }
    assert!(!page.more);
    assert!(!page.push(of(fit, NAME_BYTES_MAX)));
    assert!(page.more && page.artifacts.len() == fit);

    // One byte less in the last name decides.
    let left = ARTIFACT_PAGE_BYTES_MAX - (fit - 1) * each;
    let longest = left - entry_bytes(&entry(String::new()));
    for (len, has_room) in [(longest - 1, true), (longest, true), (longest + 1, false)] {
        let mut page = ArtifactPage::default();
        for index in 0..fit - 1 {
            assert!(page.push(of(index, NAME_BYTES_MAX)));
        }
        assert_eq!(page.push(of(fit, len)), has_room, "{len}");
        assert_eq!(page.more, !has_room, "{len}");
        // The brackets take one byte more than the commas that are counted.
        let json = serde_json::to_vec(&page.artifacts).unwrap().len();
        let is_full = json == ARTIFACT_PAGE_BYTES_MAX + 1;
        assert_eq!(is_full, len == longest, "{len}: {json}");
    }
}

#[test]
fn every_key_fits_on_a_page() {
    // A control character takes six bytes in JSON.
    let mut page = ArtifactPage::default();
    assert!(page.push(entry("\u{1}".repeat(ARTIFACT_KEY_BYTES_MAX))));
}

#[test]
fn keys_are_in_the_order_of_their_names() {
    let keys = [
        "a", "a/b", "a/b/c", "a/b-c", "a-b", "a0", "b/a", "b/a/x", "b/a!/x", "\u{fc}/x",
    ];
    for (index, key) in keys.iter().enumerate() {
        for (other, second) in keys.iter().enumerate() {
            assert_eq!(
                compare_keys(key, second),
                index.cmp(&other),
                "{key} {second}"
            );
        }
    }
}

#[test]
fn a_question_or_answer_with_an_impossible_key_is_refused() {
    let ask = |after: &str| SpaceIpcRequest::ListArtifacts {
        ipc_version: IPC_VERSION_V1,
        after: Some(after.to_owned()),
    };
    let answer = |keys: &[&str], more| SpaceIpcResponse::Artifacts {
        artifacts: keys.iter().map(|key| entry((*key).to_owned())).collect(),
        more,
    };
    assert!(ask("a/b").validate().is_ok());
    assert!(answer(&["a", "a/b"], true).validate().is_ok());
    assert!(answer(&[], false).validate().is_ok());
    // A client that asks for more would ask the same again.
    assert!(answer(&[], true).validate().is_err());
    for key in ["", "/a", "a/../b", &"k".repeat(ARTIFACT_KEY_BYTES_MAX + 1)] {
        assert!(ask(key).validate().is_err(), "{key:?}");
        assert!(answer(&["a", key], false).validate().is_err(), "{key:?}");
    }
}
