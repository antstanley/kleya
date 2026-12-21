//! Exact lookups of dedicated items. Store metadata is not a trust anchor.
use super::{allowed, invalid, io, parse, tool, Error, Grant, Result};
use aws_lc_rs::signature::{UnparsedPublicKey, ED25519, ML_DSA_65};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::sources::{vault_host, Provider as P};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const ML_DSA_65_PUB_BYTES: usize = 1952;
const ED25519_PUB_BYTES: usize = 32;
const HYBRID_PUB_BYTES: usize = ML_DSA_65_PUB_BYTES + ED25519_PUB_BYTES;
const ML_DSA_65_SIG_BYTES: usize = 3309;
const ED25519_SIG_BYTES: usize = 64;
const HYBRID_SIG_BYTES: usize = ML_DSA_65_SIG_BYTES + ED25519_SIG_BYTES;
const _: () = assert!(HYBRID_PUB_BYTES == 1984);
const _: () = assert!(HYBRID_SIG_BYTES == 3373);

fn denied() -> Error {
    invalid("check session store authorization")
}

pub(super) fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(denied)
}
pub(super) fn read(path: &Path) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).map_err(|_| denied())?;
    if !file.metadata().is_ok_and(|v| v.is_file()) {
        return Err(denied());
    }
    let mut data = vec![];
    file.take(tool::LIMIT + 1)
        .read_to_end(&mut data)
        .map_err(|_| io("cannot read session metadata"))?;
    if data.len() as u64 > tool::LIMIT {
        return Err(denied());
    }
    Ok(data)
}

fn ed25519_signature(key: &[u8], message: &[u8], sig: &[u8]) -> Result<()> {
    let key = STANDARD.decode(key.trim_ascii()).map_err(|_| denied())?;
    let sig = STANDARD.decode(sig.trim_ascii()).map_err(|_| denied())?;
    if key.len() != ED25519_PUB_BYTES || sig.len() != ED25519_SIG_BYTES {
        return Err(denied());
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(message, &sig)
        .map_err(|_| denied())
}

fn hybrid_signature(key: &[u8], message: &[u8], sig: &[u8]) -> Result<()> {
    let key = STANDARD.decode(key.trim_ascii()).map_err(|_| denied())?;
    let sig = STANDARD.decode(sig.trim_ascii()).map_err(|_| denied())?;
    if key.len() != HYBRID_PUB_BYTES || sig.len() != HYBRID_SIG_BYTES {
        return Err(denied());
    }
    let (pq_pub, ed_pub) = key.split_at(ML_DSA_65_PUB_BYTES);
    let (pq_sig, ed_sig) = sig.split_at(ML_DSA_65_SIG_BYTES);
    debug_assert_eq!(ed_pub.len(), ED25519_PUB_BYTES);
    debug_assert_eq!(ed_sig.len(), ED25519_SIG_BYTES);
    UnparsedPublicKey::new(&ML_DSA_65, pq_pub)
        .verify(message, pq_sig)
        .map_err(|_| denied())?;
    UnparsedPublicKey::new(&ED25519, ed_pub)
        .verify(message, ed_sig)
        .map_err(|_| denied())
}

fn op(preset: &str, selector: &str) -> Result<Vec<u8>> {
    #[derive(serde::Deserialize)]
    struct Field {
        label: String,
        value: String,
    }

    let [account, vault, item] = selector.split('/').collect::<Vec<_>>()[..] else {
        return Err(denied());
    };
    let expected_label = format!("kleya-{preset}");
    let mut cmd = tool::local(
        "op",
        &[
            "item",
            "get",
            item,
            "--account",
            account,
            "--vault",
            vault,
            "--fields",
            &format!("label={expected_label}"),
            "--reveal",
            "--format",
            "json",
        ],
    );
    cmd.env("OP_BIOMETRIC_UNLOCK_ENABLED", "false");
    for session in ["OP_SESSION".to_owned(), format!("OP_SESSION_{account}")] {
        if let Some(value) = std::env::var_os(&session) {
            cmd.env(session, value);
        }
    }
    let field: Field = parse(&tool::capture(cmd, &[])?)?;
    if field.label != expected_label {
        return Err(denied());
    }
    Ok(field.value.into_bytes())
}

pub(super) fn issue(provider: P, selector: &str, preset: &str, identity: &str) -> Result<Grant> {
    assert_ne!(preset, "");
    let root = home()?.join(".config/kleya/session");
    let data = match provider {
        P::MacosKeychain => macos(preset, selector)?,
        P::WindowsCredentialManager => windows(&root, preset, selector)?,
        P::Op => op(preset, selector)?,
        P::Az => azure(selector)?,
        _ => return Err(denied()),
    };
    let grant: Grant = parse(&data)?;
    if !grant.verified || grant.identity != identity || !allowed(preset, &grant) {
        return Err(denied());
    }
    if preset == "azure"
        && format!(
            "{}/{}",
            grant.values["AZURE_TENANT_ID"], grant.values["AZURE_CLIENT_ID"]
        ) != identity
    {
        return Err(denied());
    }
    // An issuer attests the exact tuple, including the service's expiry and
    // scoped authority. A copied item cannot authorize a different binding.
    let message = serde_json::to_vec(&(
        "kleya-session-v2",
        preset,
        provider.name(),
        selector,
        &grant,
    ))
    .map_err(|_| denied())?;
    hybrid_signature(
        &read(&root.join(format!("{preset}.pub")))?,
        &message,
        &read(&root.join(format!("{preset}.sig")))?,
    )?;
    debug_assert!(grant.verified);
    Ok(grant)
}

fn azure(selector: &str) -> Result<Vec<u8>> {
    let domain = vault_host(selector).ok_or_else(denied)?;
    let suffix = tool::text(tool::local(
        "az",
        &[
            "cloud",
            "show",
            "--query",
            "suffixes.keyvaultDns",
            "-o",
            "tsv",
            "--only-show-errors",
        ],
    ))?;
    if domain.split_once('.').map(|(_, s)| s) != suffix.strip_prefix('.') {
        return Err(denied());
    }
    let value: String = parse(&tool::capture(
        tool::local(
            "az",
            &[
                "keyvault",
                "secret",
                "show",
                "--id",
                selector,
                "--query",
                "value",
                "-o",
                "json",
                "--only-show-errors",
            ],
        ),
        &[],
    )?)?;
    Ok(value.into_bytes())
}

#[cfg(target_os = "macos")]
fn macos(preset: &str, selector: &str) -> Result<Vec<u8>> {
    use security_framework::item::{ItemClass, ItemSearchOptions, SearchResult};
    mac_lookup(preset, selector, |service, account| {
        let matches = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(service)
            .account(account)
            .load_data(true)
            .limit(2)
            .search()
            .map_err(security_framework::base::Error::code)?;
        matches
            .into_iter()
            .map(|item| match item {
                SearchResult::Data(bytes) => Ok(bytes),
                _ => Err(-25300),
            })
            .collect()
    })
}

#[cfg(any(test, target_os = "macos"))]
fn mac_lookup(
    preset: &str,
    selector: &str,
    lookup: impl FnOnce(&str, &str) -> std::result::Result<Vec<Vec<u8>>, i32>,
) -> Result<Vec<u8>> {
    let mut items =
        lookup(&format!("dev.kleya.session.{preset}"), selector).map_err(|code| match code {
            -128 => Error::UserAborted,
            -25300 | -25293 | -25308 | -25299 => denied(),
            _ => io("Keychain unavailable"),
        })?;
    if items.len() != 1 {
        return Err(denied());
    }
    items.pop().ok_or_else(denied)
}
#[cfg(not(target_os = "macos"))]
fn macos(_preset: &str, _selector: &str) -> Result<Vec<u8>> {
    Err(denied())
}

fn bridge(script: &[u8], sig: &[u8]) -> Result<String> {
    ed25519_signature(include_bytes!("bridge.pub"), script, sig)?;
    let utf16: Vec<u8> = std::str::from_utf8(script)
        .map_err(|_| denied())?
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    Ok(STANDARD.encode(utf16))
}

fn interop(release: &str, handlers: &Path) -> bool {
    release.to_ascii_lowercase().contains("microsoft")
        && std::fs::read_dir(handlers).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("WSLInterop")
                    && std::fs::read_to_string(entry.path()).is_ok_and(|info| {
                        info.lines().next() == Some("enabled")
                            && info.lines().any(|line| line == "interpreter /init")
                    })
            })
        })
}

fn windows_blob(response: &[u8]) -> Result<Vec<u8>> {
    let blob = STANDARD.decode(response).map_err(|_| denied())?;
    // CredWriteW accepts opaque blobs. GUI and cmdkey password entries use
    // UTF-16LE, whereas an issuer can store the UTF-8 JSON bytes directly.
    if blob.is_empty() || blob.len() > 2560 {
        return Err(denied());
    }
    if !blob.contains(&0) {
        return Ok(blob);
    }
    let (pairs, remainder) = blob.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(denied());
    }
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    String::from_utf16(&units)
        .map(String::into_bytes)
        .map_err(|_| denied())
}

fn windows(root: &Path, preset: &str, selector: &str) -> Result<Vec<u8>> {
    const PS: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
    if !interop(
        &std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default(),
        Path::new("/proc/sys/fs/binfmt_misc"),
    ) || !Path::new(PS).is_file()
    {
        return Err(denied());
    }
    let code = bridge(
        &read(&root.join("kleya-session.ps1"))?,
        &read(&root.join("kleya-session.sig"))?,
    )?;
    let sid = String::from_utf8(read(&root.join("windows.sid"))?).map_err(|_| denied())?;
    if !sid.trim().starts_with("S-1-") {
        return Err(denied());
    }
    let request = serde_json::json!({"sid":sid.trim(),"preset":preset,"selector":selector});
    let response = tool::bridge_capture(
        tool::local(
            PS,
            &[
                "-NoLogo",
                "-NonInteractive",
                "-NoProfile",
                "-EncodedCommand",
                &code,
            ],
        ),
        format!("{request}\n").as_bytes(),
    )?;
    match response.trim_ascii() {
        b"cancel" => Err(Error::UserAborted),
        b"denied" => Err(denied()),
        value => windows_blob(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wsl_interop_handlers_and_blob_encodings() {
        let dir = tempfile::tempdir().unwrap();
        let release = "6.6.87.2-microsoft-standard-WSL2";
        for name in ["WSLInterop", "WSLInterop-late"] {
            let path = dir.path().join(name);
            for bad in [
                "disabled\ninterpreter /init",
                "enabled\ninterpreter /tmp/init",
            ] {
                std::fs::write(&path, bad).unwrap();
                assert!(!interop(release, dir.path()));
            }
            std::fs::write(&path, "enabled\ninterpreter /init\nflags: PF\n").unwrap();
            assert!(interop(release, dir.path()));
            assert!(!interop("Linux", dir.path()));
            std::fs::remove_file(path).unwrap();
        }
        let json = r#"{"secret":"λ🔑"}"#;
        let wide: Vec<_> = json.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for data in [json.as_bytes(), wide.as_slice()] {
            assert_eq!(
                windows_blob(STANDARD.encode(data).as_bytes()).unwrap(),
                json.as_bytes()
            );
        }
        for bad in [vec![], vec![0, 0xd8], vec![b'{', 0, b'}'], vec![1; 2561]] {
            assert!(windows_blob(STANDARD.encode(bad).as_bytes()).is_err());
        }
    }
    #[test]
    fn exact_keychain_lookup() {
        for result in [
            Err(-25300),
            Err(-25293),
            Err(-25308),
            Err(-25299),
            Ok(vec![]),
            Ok(vec![vec![1], vec![2]]),
        ] {
            let mut calls = 0;
            let r = mac_lookup("agent", "dedicated", |service, account| {
                calls += 1;
                assert_eq!((service, account), ("dev.kleya.session.agent", "dedicated"));
                result
            });
            assert_eq!(calls, 1);
            assert!(matches!(r, Err(Error::ConfigInvalid { .. })));
        }
        assert!(matches!(
            mac_lookup("agent", "dedicated", |_, _| Err(-128)),
            Err(Error::UserAborted)
        ));
    }

    #[test]
    fn signed_windows_package() {
        let script = include_bytes!("../../../../tools/windows-session/kleya-session.ps1");
        let sig = include_bytes!("../../../../tools/windows-session/kleya-session.sig");
        assert!(bridge(script, sig).is_ok());
        assert!(bridge(&script[1..], sig).is_err());
    }

    #[test]
    fn hybrid_mldsa65_ed25519_requires_both_halves() {
        use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _, PqdsaKeyPair, ML_DSA_65_SIGNING};
        let pq = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32]).unwrap();
        let ed = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).unwrap();
        let msg = b"[\"kleya-session-v2\",\"agent\",\"op\",\"id\",{}]";
        let mut pub_raw = pq.public_key().as_ref().to_vec();
        pub_raw.extend_from_slice(ed.public_key().as_ref());
        let mut sig_raw = vec![0u8; ML_DSA_65_SIG_BYTES];
        assert_eq!(pq.sign(msg, &mut sig_raw).unwrap(), ML_DSA_65_SIG_BYTES);
        sig_raw.extend_from_slice(ed.sign(msg).as_ref());

        let pub_b64 = STANDARD.encode(&pub_raw);
        let sig_b64 = STANDARD.encode(&sig_raw);
        assert!(hybrid_signature(pub_b64.as_bytes(), msg, sig_b64.as_bytes()).is_ok());

        // Corrupting the ML-DSA-65 signature half while Ed25519 remains valid fails.
        let mut bad_pq = sig_raw.clone();
        bad_pq[0] ^= 1;
        assert!(
            hybrid_signature(pub_b64.as_bytes(), msg, STANDARD.encode(&bad_pq).as_bytes()).is_err()
        );

        // Corrupting the Ed25519 signature half while ML-DSA-65 remains valid fails.
        let mut bad_ed = sig_raw.clone();
        bad_ed[ML_DSA_65_SIG_BYTES + 1] ^= 1;
        assert!(
            hybrid_signature(pub_b64.as_bytes(), msg, STANDARD.encode(&bad_ed).as_bytes()).is_err()
        );

        // Bare 32-byte Ed25519 key / 64-byte signature downgrade is rejected.
        assert!(hybrid_signature(
            STANDARD.encode(ed.public_key().as_ref()).as_bytes(),
            msg,
            STANDARD.encode(ed.sign(msg).as_ref()).as_bytes()
        )
        .is_err());

        // Corrupting either public key half independently fails verification.
        let mut bad_pq_pub = pub_raw.clone();
        bad_pq_pub[0] ^= 1;
        assert!(hybrid_signature(
            STANDARD.encode(&bad_pq_pub).as_bytes(),
            msg,
            sig_b64.as_bytes()
        )
        .is_err());
        let mut bad_ed_pub = pub_raw.clone();
        bad_ed_pub[ML_DSA_65_PUB_BYTES] ^= 1;
        assert!(hybrid_signature(
            STANDARD.encode(&bad_ed_pub).as_bytes(),
            msg,
            sig_b64.as_bytes()
        )
        .is_err());

        // A signature over a `kleya-session-v1` tuple is rejected when checked as v2.
        let v1_msg = b"[\"kleya-session-v1\",\"agent\",\"op\",\"id\",{}]";
        let mut v1_sig = vec![0u8; ML_DSA_65_SIG_BYTES];
        assert_eq!(pq.sign(v1_msg, &mut v1_sig).unwrap(), ML_DSA_65_SIG_BYTES);
        v1_sig.extend_from_slice(ed.sign(v1_msg).as_ref());
        assert!(
            hybrid_signature(pub_b64.as_bytes(), msg, STANDARD.encode(&v1_sig).as_bytes()).is_err()
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
#[ignore = "requires an unlocked disposable macOS login keychain"]
fn native_mac_item() {
    use security_framework::passwords::{delete_generic_password, set_generic_password};
    let label = format!(
        "test-{}-{}",
        std::process::id(),
        super::now().unwrap().as_nanos()
    );
    let service = "dev.kleya.session.agent";
    set_generic_password(service, &label, b"synthetic").unwrap();
    let item = macos("agent", &label);
    let wrong = macos("github", &label);
    delete_generic_password(service, &label).unwrap();
    assert_eq!(item.unwrap(), b"synthetic");
    assert!(wrong.is_err());
}
