//! Run local helper fixtures in an isolated test process. No user credentials.
use super::{
    tests::{plan, script},
    *,
};
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _, PqdsaKeyPair, ML_DSA_65_SIGNING};
use kleya_core::sources::{Provider as P, SessionSource};
use std::fs;

fn write_hybrid_pin(root: &Path, preset: &str, seed: u8, message: &[u8]) {
    let pq = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32]).unwrap();
    let ed = Ed25519KeyPair::from_seed_unchecked(&[seed.wrapping_add(100); 32]).unwrap();
    let mut pub_bytes = pq.public_key().as_ref().to_vec();
    pub_bytes.extend_from_slice(ed.public_key().as_ref());
    let mut pq_sig = vec![0u8; ML_DSA_65_SIGNING.signature_len()];
    let n = pq.sign(message, &mut pq_sig).unwrap();
    assert_eq!(n, pq_sig.len());
    let mut sig_bytes = pq_sig;
    sig_bytes.extend_from_slice(ed.sign(message).as_ref());
    fs::write(
        root.join(format!("{preset}.pub")),
        STANDARD.encode(pub_bytes),
    )
    .unwrap();
    fs::write(
        root.join(format!("{preset}.sig")),
        STANDARD.encode(sig_bytes),
    )
    .unwrap();
}

#[test]
fn isolated_sources() {
    const NAME: &str = "session::fixtures::isolated_sources";
    if std::env::var_os("KLEYA_SOURCE_FIXTURE").is_some() {
        exercise();
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("PATH", tmp.path())
        .env("KLEYA_SOURCE_FIXTURE", "1")
        .env("AWS_PROFILE", "provisioning")
        .env("GH_TOKEN", "ambient")
        .env("OP_SESSION", "synthetic-session")
        .env("OP_SERVICE_ACCOUNT_TOKEN", "ambient")
        .args(["--exact", NAME, "--nocapture"]);
    if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", path);
    }
    assert!(cmd.status().unwrap().success());
    assert!(tmp.path().join("complete").exists());
}

fn exercise() {
    script(
        Path::new("gh"),
        r#"
test -z "$GH_TOKEN" && test "$*" = "auth token --no-refresh --hostname github.com --user alice" || exit 2
echo github >> calls
echo synthetic-gh"#,
    );
    script(
        Path::new("gcloud"),
        r#"
test "$*" = "auth print-access-token alice@example.com --quiet" || exit 2
echo google >> calls
echo synthetic-google"#,
    );
    script(
        Path::new("curl"),
        r#"
case "$*" in
 *synthetic*) exit 2 ;;
 *api.github.com/user)
   read -r line
   test "$line" = "Authorization: Bearer synthetic-gh" || exit 2
   printf 'HTTP/2 200 OK\r\nGitHub-Authentication-Token-Expiration: 2100-01-01 00:00:00 UTC\r\n\r\n{"login":"alice"}' ;;
 *googleapis.com/tokeninfo)
   read -r line
   test "$line" = synthetic-google || exit 2
   echo '{"email":"alice@example.com","exp":"4102444800","email_verified":"true"}' ;;
 *) exit 2 ;;
esac"#,
    );
    let mut p = plan();
    p.credentials.gcp = true;
    p.credential_sources.insert(
        "gcp".into(),
        SessionSource {
            provider: P::Gcloud,
            selector: "alice@example.com".into(),
            identity: "alice@example.com".into(),
        },
    );
    fs::create_dir_all(".config/gh").unwrap();
    fs::write(
        ".config/gh/hosts.yml",
        "other.example: {}\ngithub.com:\n  git_protocol: https\n  user: alice\n  users:\n    alice:\n",
    )
    .unwrap();
    let mut count = 0;
    let packet = authorize(
        &p,
        None,
        &mut |_| {
            count += 1;
            true
        },
        || {
            assert!(!Path::new("calls").exists());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(count, 2);
    assert_eq!(packet.values.len(), 2);
    assert_eq!(packet.expires, 4_102_444_800);
    assert_eq!(fs::read_to_string("calls").unwrap(), "github\ngoogle\n");
    fs::write(
        ".config/gh/hosts.yml",
        "github.com:\n  user: alice\n  users:\n    alice: {}\n    bob: {}\n",
    )
    .unwrap();
    assert!(authorize(&p, None, &mut |_| true, || Ok(())).is_err());
    for host in [
        "github.com:\n  user: alice\n  users:\n    alice:\n      oauth_token: synthetic\n",
        "github.com:\n  user: alice\n  oauth_token: synthetic\n  users:\n    alice: {}\n",
    ] {
        fs::write(".config/gh/hosts.yml", host).unwrap();
        assert!(authorize(&p, None, &mut |_| unreachable!(), || unreachable!()).is_err());
    }
    assert_eq!(fs::read_to_string("calls").unwrap(), "github\ngoogle\n");
    git();
    daemon();
    expired_sso();
    azure();
    stores();
    fs::write("complete", "ok").unwrap();
}

fn git() {
    let fp = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    script(Path::new("ssh-add"), &format!("echo '256 {fp} user'"));
    script(
        Path::new("git"),
        r#"case "$*" in
    "config --global --get user.name") echo Alice ;;
    "config --global --get user.email") echo alice@example.com ;;
    *) exit 2 ;; esac"#,
    );
    let mut p = plan();
    p.credentials.github = false;
    p.credentials.git = true;
    let packet = authorize(
        &p,
        None,
        &mut |q| q.contains(fp) || q.contains("GIT_AUTHOR_NAME"),
        || Ok(()),
    )
    .unwrap();
    assert_eq!(packet.values.len(), 1);
    assert_eq!(packet.values["GIT_AUTHOR_NAME"], "Alice");
    script(Path::new("ssh-add"), "echo '256 other'");
    let prepared = Prepared {
        fingerprint: packet.fingerprint,
        data: String::new(),
        expires: packet.expires,
    };
    assert!(prepared.check().is_err());
    script(Path::new("ssh-add"), &format!("echo '256 {fp} user'"));
    script(Path::new("git"), "printf 'Alice\\n\\n'");
    assert!(authorize(&p, None, &mut |_| true, || unreachable!()).is_err());
    assert!(Prepared {
        expires: 1,
        ..prepared
    }
    .check()
    .is_err());
}

fn daemon() {
    let binding = SessionSource {
        provider: P::Credsd,
        selector: "dev".into(),
        identity: "111122223333/Dev".into(),
    };
    let choice = Choice::resolve("aws", None, Some(&binding)).unwrap();
    assert!(Choice::resolve("aws", Some(Path::new("relative")), Some(&binding)).is_err());
    assert_eq!(
        Choice::resolve("aws", Some(Path::new("/override")), Some(&binding))
            .unwrap()
            .name(),
        "external"
    );
    for body in [
        "exit 1",
        "echo malformed",
        r#"echo '{"Version":1,"AccessKeyId":"ASIAfake","SecretAccessKey":"private","SessionToken":"token","Expiration":"2001-01-01T00:00:00Z"}'"#,
    ] {
        script(
            Path::new("creds"),
            &format!(
                r#"test -z "$AWS_PROFILE" && test "$*" = "get --credential dev --format credential-process" || exit 3
echo call >> daemon
{body}"#
            ),
        );
        assert!(choice.issue(&binding.identity, BTreeMap::new()).is_err());
    }
    assert_eq!(fs::read_to_string("daemon").unwrap().lines().count(), 3);
}

fn stores() {
    let root = Path::new(".config/kleya/session");
    fs::create_dir_all(root).unwrap();
    let selector =
        "aaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccc";
    let grant = Grant {
        identity: "alice".into(),
        verified: true,
        expires: 4_102_444_800,
        values: BTreeMap::from([("OPENAI_API_KEY".into(), "synthetic".into())]),
    };
    let message =
        serde_json::to_vec(&("kleya-session-v2", "agent", "op", selector, &grant)).unwrap();
    write_hybrid_pin(root, "agent", 42, &message);
    let field =
        serde_json::json!({"label":"kleya-agent","value":serde_json::to_string(&grant).unwrap()});
    script(
        Path::new("op"),
        &format!(
            r#"test "$OP_SESSION" = synthetic-session && test -z "$OP_SERVICE_ACCOUNT_TOKEN" || exit 2
echo '{field}'"#
        ),
    );
    assert!(stores::issue(P::Op, selector, "agent", "alice").is_ok());
    script(
        Path::new("op"),
        &format!("echo '{field}'").replace("synthetic", "changed"),
    );
    assert!(stores::issue(P::Op, selector, "agent", "alice").is_err());
}

fn azure() {
    let selector = "https://dev.vault.azure.net/secrets/kleya/0123456789abcdef0123456789abcdef";
    let identity = "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222";
    let grant = Grant {
        identity: identity.into(),
        verified: true,
        expires: 4_102_444_800,
        values: BTreeMap::from([
            (
                "AZURE_TENANT_ID".into(),
                "11111111-1111-4111-8111-111111111111".into(),
            ),
            (
                "AZURE_CLIENT_ID".into(),
                "22222222-2222-4222-8222-222222222222".into(),
            ),
            ("AZURE_CLIENT_SECRET".into(), "synthetic".into()),
        ]),
    };
    let root = Path::new(".config/kleya/session");
    fs::create_dir_all(root).unwrap();
    let message =
        serde_json::to_vec(&("kleya-session-v2", "azure", "az", selector, &grant)).unwrap();
    write_hybrid_pin(root, "azure", 43, &message);
    let value = serde_json::to_string(&serde_json::to_string(&grant).unwrap()).unwrap();
    script(
        Path::new("az"),
        &format!(
            r#"case "$1" in
cloud) echo .vault.azure.net ;;
keyvault) echo lookup >> vault; printf '%s' '{value}' ;;
*) exit 2 ;;
esac"#
        ),
    );
    assert!(stores::issue(P::Az, selector, "azure", identity).is_ok());
    assert!(stores::issue(
        P::Az,
        "https://fake.example.org/secrets/kleya/id",
        "azure",
        identity
    )
    .is_err());
    assert_eq!(fs::read_to_string("vault").unwrap(), "lookup\n");
}

fn expired_sso() {
    fs::create_dir_all(".aws/sso/cache").unwrap();
    fs::write(
        ".aws/config",
        r"[profile provisioning]
aws_access_key_id=never-use
aws_secret_access_key=never-use
[profile isolated]
sso_session=expired
sso_account_id=111122223333
sso_role_name=Developer
credential_process=never-run
[sso-session expired]
sso_start_url=https://example.invalid/start
sso_region=us-east-1
",
    )
    .unwrap();
    let path = format!(
        ".aws/sso/cache/{}.json",
        hex::encode(aws_lc_rs::digest::digest(
            &aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY,
            b"expired"
        ))
    );
    fs::write(
        path,
        r#"{"accessToken":"synthetic","expiresAt":"2000-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    script(Path::new("never-run"), "echo called > forbidden");
    assert!(tool::run(kleya_aws::session::sso("isolated")).is_err());
    assert!(tool::run(kleya_aws::session::sso("provisioning")).is_err());
    assert!(!Path::new("forbidden").exists());
}
