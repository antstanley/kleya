//! The step that installs mise and Node.js, with stubs for the network and for `sudo`.

use super::*;
use std::path::Path;

const WARNING: &str = "\nkleya: warning: Node.js was not installed\n";
const NODE_MAJOR: u8 = 22;

const CONFIGURATION: &str = r#"[settings.shims]
untrusted_config = "skip"

[settings.node]
compile = false

[tools]
node = "22"
"#;
const PROFILE: &str = r#"case ":$PATH:" in
*":$HOME/.local/share/mise/shims:"*) ;;
*) PATH="$PATH:$HOME/.local/share/mise/shims" ;;
esac
"#;

/// Files of the system are written below the home directory.
const SUDO: &str = r#"#!/bin/sh
for arg; do
    shift
    case $arg in /etc/*) arg=$HOME$arg ;; esac
    set -- "$@" "$arg"
done
exec "$@"
"#;
/// The real `timeout`, with one second for each limit, if it is called as expected.
const TIMEOUT: &str = r#"#!/bin/sh
[ "$1 $2 $3" = '-k 10 120' ] || exit 125
shift 3
exec /usr/bin/timeout -k 1 1 "$@"
"#;

/// Which digest the step expects.
#[derive(Clone, Copy)]
enum Digest {
    Matching,
    OfTheTemplate,
}

/// Pack a script in the place of mise, which notes its arguments and then runs `behavior`.
fn pack(home: &Path, behavior: &str) {
    let bin = home.join("release/mise/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mise = format!("#!/bin/sh\necho \"$*\" >>~/calls\n{behavior}\n");
    std::fs::write(bin.join("mise"), mise).unwrap();
    let packed = std::process::Command::new("tar")
        .arg("-czf")
        .arg(home.join("archive"))
        .arg("-C")
        .arg(home.join("release"))
        .arg("mise")
        .status();
    assert!(packed.unwrap().success());
}

fn sha256(file: &Path) -> String {
    let output = std::process::Command::new("sha256sum").arg(file).output();
    let line = String::from_utf8(output.unwrap().stdout).unwrap();
    let digest = line.split(' ').next().unwrap().to_owned();
    assert_eq!(digest.len(), 64, "{line}");
    digest
}

/// `steps` with `digest` in place of those of mise for the two architectures.
fn with_digest(steps: &str, digest: &str) -> String {
    let mut parts = steps.split(" sum=").map(str::to_owned);
    let before = parts.next().unwrap();
    let after = parts.map(|mut part| {
        assert!(part[..64].bytes().all(|byte| byte.is_ascii_hexdigit()));
        part.replace_range(..64, digest);
        part
    });
    let replaced = std::iter::once(before).chain(after);
    let replaced = replaced.collect::<Vec<_>>().join(" sum=");
    assert_eq!(replaced.matches(digest).count(), 2, "{replaced}");
    replaced
}

/// Run the step in `home`. `curl` saves the packed release and then runs `after_download`.
fn install_nodejs(home: &Path, after_download: &str, digest: Digest) -> (bool, String) {
    for directory in ["etc/profile.d", "tmp"] {
        std::fs::create_dir_all(home.join(directory)).unwrap();
    }
    let curl = format!(
        "#!/bin/sh\nfor url; do :; done\n\
         case \"$url\" in\n\
         https://github.com/jdx/mise/releases/download/v*/mise-v*-linux-*.tar.gz) ;;\n\
         *) exit 9 ;;\nesac\n\
         while [ \"$1\" != -o ]; do shift; done\n\
         cp ~/archive \"$2\"\n{after_download}\n"
    );
    let cfg = AwsProviderConfig {
        node_major: NODE_MAJOR,
        ..sample_cfg("https", false, false)
    };
    let spec = sample_spec(Enrollment::Fingerprint, &["nodes"]);
    let script = render_node_bootstrap(&spec, &cfg).unwrap();
    let steps = user_setup(&script).split("# Node.js.").nth(1).unwrap();
    let steps = steps.split("\n\ncurl ").next().unwrap();
    let steps = match digest {
        Digest::Matching => with_digest(steps, &sha256(&home.join("archive"))),
        Digest::OfTheTemplate => steps.to_owned(),
    };
    let stubs = [
        ("curl", curl.as_str()),
        ("sudo", SUDO),
        ("timeout", TIMEOUT),
    ];
    run_steps(home, &stubs, &format!("export TMPDIR=~/tmp\n#{steps}"))
}

/// Nothing of the download stays, whatever happened.
fn assert_clean(home: &Path) {
    let left = std::fs::read_dir(home.join("tmp")).unwrap();
    assert_eq!(left.count(), 0);
}

#[test]
fn mise_is_installed_and_gets_the_configured_version_of_nodejs() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    pack(home, "true");
    let (finished, log) = install_nodejs(home, "", Digest::Matching);
    assert!(finished && !log.contains(WARNING), "{log}");
    let read = |path: &str| std::fs::read_to_string(home.join(path)).unwrap();
    assert_eq!(read("etc/mise/conf.d/kleya.toml"), CONFIGURATION);
    assert_eq!(read("etc/profile.d/kleya-mise.sh"), PROFILE);
    assert_eq!(read("calls"), "install -y node\n");
    assert_clean(home);
}

#[test]
fn a_mise_that_does_not_arrive_as_expected_is_not_installed() {
    let cut = "head -c 100 ~/archive >\"$2\"";
    for (after_download, digest) in [
        ("exit 22", Digest::Matching),
        (cut, Digest::Matching),
        ("", Digest::OfTheTemplate),
    ] {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        pack(home, "true");
        let (finished, log) = install_nodejs(home, after_download, digest);
        assert!(finished && log.contains(WARNING), "{after_download}: {log}");
        assert!(!home.join(".local/bin/mise").exists(), "{log}");
        assert!(!home.join("calls").exists(), "{log}");
        assert_clean(home);
    }
}

#[test]
fn a_nodejs_that_fails_or_hangs_leaves_a_ready_node() {
    const HANG_SECONDS: u64 = 12;
    let hang = format!("trap '' TERM; sleep {HANG_SECONDS}");
    for behavior in ["exit 1", hang.as_str()] {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        pack(home, behavior);
        let begun = std::time::Instant::now();
        let (finished, log) = install_nodejs(home, "", Digest::Matching);
        assert!(begun.elapsed().as_secs() < HANG_SECONDS / 2, "{log}");
        assert!(finished && log.contains(WARNING), "{behavior}: {log}");
        // It stays, so that `mise install` can complete the installation later.
        assert!(home.join(".local/bin/mise").exists(), "{log}");
        assert_clean(home);
    }
}
