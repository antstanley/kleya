//! Exact lookups of dedicated items. Store metadata is not a trust anchor.
use super::{allowed, invalid, io, parse, tool, Error, Grant, Result, STANDARD};
use base64::Engine as _;
use kleya_core::sources::{vault_host, Provider as P};
use ring::signature::{UnparsedPublicKey, ED25519};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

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

fn signature(key: &[u8], message: &[u8], sig: &[u8]) -> Result<()> {
    let key = STANDARD.decode(key.trim_ascii()).map_err(|_| denied())?;
    let sig = STANDARD.decode(sig.trim_ascii()).map_err(|_| denied())?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(message, &sig)
        .map_err(|_| denied())
}

pub(super) fn issue(provider: P, selector: &str, preset: &str, identity: &str) -> Result<Grant> {
    let root = home()?.join(".config/kleya/session");
    let data = match provider {
        P::MacosKeychain => macos(preset, selector)?,
        P::WindowsCredentialManager => windows(&root, preset, selector)?,
        P::Op => {
            #[derive(serde::Deserialize)]
            struct Field {
                label: String,
                value: String,
            }

            let [account, vault, item] = selector.split('/').collect::<Vec<_>>()[..] else {
                return Err(denied());
            };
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
                    &format!("label=kleya-{preset}"),
                    "--reveal",
                    "--format",
                    "json",
                ],
            );
            cmd.env("OP_BIOMETRIC_UNLOCK_ENABLED", "false");
            let session = format!("OP_SESSION_{account}");
            if let Some(value) = std::env::var_os(&session) {
                cmd.env(session, value);
            }
            let field: Field = parse(&tool::capture(cmd, &[])?)?;
            if field.label != format!("kleya-{preset}") {
                return Err(denied());
            }
            field.value.into_bytes()
        }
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
        "kleya-session-v1",
        preset,
        provider.name(),
        selector,
        &grant,
    ))
    .map_err(|_| denied())?;
    signature(
        &read(&root.join(format!("{preset}.pub")))?,
        &message,
        &read(&root.join(format!("{preset}.sig")))?,
    )?;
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
    if !matches!(
        suffix.as_str(),
        ".vault.azure.net"
            | ".vault.azure.cn"
            | ".vault.usgovcloudapi.net"
            | ".vault.microsoftazure.de"
    ) || !domain
        .strip_suffix(&suffix)
        .is_some_and(|v| !v.is_empty() && !v.contains('.'))
    {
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
    signature(include_bytes!("bridge.pub"), script, sig)?;
    let utf16: Vec<u8> = std::str::from_utf8(script)
        .map_err(|_| denied())?
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    Ok(STANDARD.encode(utf16))
}

fn windows(root: &Path, preset: &str, selector: &str) -> Result<Vec<u8>> {
    const PS: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
    if !Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists() || !Path::new(PS).is_file() {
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
    let response = tool::capture(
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
        value => STANDARD.decode(value).map_err(|_| denied()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
