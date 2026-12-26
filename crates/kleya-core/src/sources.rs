//! Public, inert source bindings. Secret material stays in adapters.
#![allow(missing_docs)]
use crate::{limits::MCP_PRESET_NAME_BYTES_MAX, Error, Result};
use serde::{
    de::{MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{collections::BTreeMap, fmt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    SshAgent,
    Gh,
    AwsSso,
    Credsd,
    Gcloud,
    Az,
    Op,
    MacosKeychain,
    WindowsCredentialManager,
}

impl Provider {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SshAgent => "ssh-agent",
            Self::Gh => "gh",
            Self::AwsSso => "aws-sso",
            Self::Credsd => "credsd",
            Self::Gcloud => "gcloud",
            Self::Az => "az",
            Self::Op => "op",
            Self::MacosKeychain => "macos-keychain",
            Self::WindowsCredentialManager => "windows-credential-manager",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionSource {
    pub provider: Provider,
    pub selector: String,
    pub identity: String,
}

pub type SessionSources = BTreeMap<String, SessionSource>;

/// Refuse last-writer-wins even for maps whose field names are dynamic.
pub fn unique_map<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
    d: D,
) -> std::result::Result<BTreeMap<String, V>, D::Error> {
    struct Unique<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map with unique keys")
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut a: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut result = BTreeMap::new();
            while let Some((key, value)) = a.next_entry()? {
                if result.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate key"));
                }
            }
            Ok(result)
        }
    }
    d.deserialize_map(Unique(std::marker::PhantomData))
}

fn label(s: &str, max: usize) -> bool {
    s.len() <= max
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn host(s: &str) -> bool {
    s.len() <= 253
        && s.split('.')
            .all(|p| label(p, 63) && !p.contains('_') && !p.ends_with('-'))
}
fn hex_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn guid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}
#[must_use]
pub fn vault_host(uri: &str) -> Option<&str> {
    let mut parts = uri.strip_prefix("https://")?.split('/');
    let domain = parts.next()?;
    let (vault, suffix) = domain.split_once('.')?;
    (host(domain)
        && (3..=24).contains(&vault.len())
        && vault.as_bytes()[0].is_ascii_alphabetic()
        && !vault.contains("--")
        && matches!(
            suffix,
            "vault.azure.net"
                | "vault.azure.cn"
                | "vault.usgovcloudapi.net"
                | "vault.microsoftazure.de"
        )
        && parts.next()? == "secrets"
        && parts.next().is_some_and(|name| {
            (1..=127).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && hex_id(parts.next()?)
        && parts.next().is_none())
    .then_some(domain)
}
/// Whether `preset` is `mcp-<name>`, which holds credentials for MCP servers of a Library.
///
/// Only a Library uses these presets. A Space refuses them.
#[must_use]
pub fn is_mcp_preset(preset: &str) -> bool {
    preset.strip_prefix("mcp-").is_some_and(|name| {
        name.len() <= MCP_PRESET_NAME_BYTES_MAX
            && name.as_bytes().first().is_some_and(|b| *b != b'-')
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}
#[must_use]
pub fn valid_identity(preset: &str, s: &str) -> bool {
    if s.is_empty()
        || s.len() > 256
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@:/+=".contains(&b))
    {
        return false;
    }
    match preset {
        "aws" => s.split_once('/').is_some_and(|(account, role)| {
            account.len() == 12
                && account.bytes().all(|b| b.is_ascii_digit())
                && (1..=64).contains(&role.len())
                && !role.contains(['/', ':'])
        }),
        "git" => s.strip_prefix("SHA256:").is_some_and(|v| {
            use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
            v.len() == 43 && STANDARD_NO_PAD.decode(v).is_ok()
        }),
        "azure" => s
            .split_once('/')
            .is_some_and(|(tenant, client)| guid(tenant) && guid(client)),
        "gcp" => s.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty()
                && !user.starts_with(['-', '.'])
                && !user.ends_with('.')
                && !user.contains("..")
                && !user.contains([':', '/'])
                && host(domain)
        }),
        "github" => label(s, 100) && !s.contains('.') && !s.ends_with('-'),
        "cloudflare" => hex_id(s),
        "agent" => true,
        _ => is_mcp_preset(preset),
    }
}
impl SessionSource {
    fn compatible(&self, preset: &str) -> bool {
        let s = self.selector.as_str();
        if s.trim().is_empty()
            || s.chars().any(char::is_control)
            || !valid_identity(preset, &self.identity)
        {
            return false;
        }
        match self.provider {
            Provider::SshAgent => preset == "git" && s == "current",
            Provider::Gh => preset == "github" && host(s),
            Provider::AwsSso | Provider::Credsd => preset == "aws" && label(s, 128),
            Provider::Gcloud => preset == "gcp" && s == self.identity,
            Provider::Az => preset == "azure" && vault_host(s).is_some(),
            Provider::Op => {
                preset != "git"
                    && s.split('/').count() == 3
                    && s.split('/')
                        .all(|v| v.len() == 26 && v.bytes().all(|b| b.is_ascii_alphanumeric()))
            }
            Provider::MacosKeychain | Provider::WindowsCredentialManager => {
                preset != "git" && label(s, 128)
            }
        }
    }
}
pub fn validate(sources: &SessionSources) -> Result<()> {
    if sources
        .iter()
        .all(|(preset, source)| source.compatible(preset))
    {
        Ok(())
    } else {
        Err(Error::ConfigInvalid {
            reason: "check credentials preset, provider, selector and identity".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_malformed_authorities_before_attachment() {
        for (preset, identity) in [
            ("azure", "tenant/client"),
            ("cloudflare", "token"),
            ("aws", "111122223333/A:B"),
            ("gcp", "a/b@example.com"),
            ("github", "a.example"),
            ("git", "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB"),
        ] {
            assert!(!valid_identity(preset, identity));
        }
        for uri in [
            "https://dev.vault.azure.net/secrets/name/latest",
            "https://dev.vault.example.org/secrets/name/0123456789abcdef0123456789abcdef",
        ] {
            assert!(vault_host(uri).is_none());
        }
    }
    #[test]
    fn mcp_presets_have_a_bounded_name() {
        for length in [1, 27, 28] {
            let preset = format!("mcp-{}", "a".repeat(length));
            assert!(is_mcp_preset(&preset) && valid_identity(&preset, "alice"));
            assert!(crate::PluginName::new(preset).is_ok());
        }
        let long = format!("mcp-{}", "a".repeat(29));
        for bad in [
            "mcp", "mcp-", "mcp--a", "mcp-A", "mcp-a_b", "mcp-a.b", "MCP-a", &long,
        ] {
            assert!(!is_mcp_preset(bad), "{bad}");
            assert!(!valid_identity(bad, "alice"), "{bad}");
        }
        assert!(is_mcp_preset("mcp-1-a-"));
    }
    #[test]
    fn provider_matrix() {
        let ids =
            "aaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccc";
        for (provider, selector, eligible) in [
            (Provider::Gh, "github.com", "github"),
            (Provider::SshAgent, "current", "git"),
            (Provider::Gcloud, "alice@example.com", "gcp"),
            (Provider::AwsSso, "dev", "aws"),
            (Provider::Credsd, "dev", "aws"),
            (
                Provider::Az,
                "https://dev.vault.azure.net/secrets/name/0123456789abcdef0123456789abcdef",
                "azure",
            ),
            (Provider::Op, ids, "store"),
            (Provider::MacosKeychain, "dev", "store"),
            (Provider::WindowsCredentialManager, "dev", "store"),
        ] {
            for (preset, identity) in [
                ("agent", "alice"),
                ("mcp-docs", "alice"),
                ("git", "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
                ("github", "alice"),
                ("aws", "111122223333/Dev"),
                (
                    "azure",
                    "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222",
                ),
                ("gcp", "alice@example.com"),
                ("cloudflare", "0123456789abcdef0123456789abcdef"),
            ] {
                let mut source = SessionSource {
                    provider,
                    selector: selector.into(),
                    identity: identity.into(),
                };
                assert_eq!(
                    source.compatible(preset),
                    eligible == preset || (eligible == "store" && preset != "git"),
                    "{provider:?} {preset}"
                );
                for bad in ["", " ", "\n", "--flag", "/tmp/path", "$(cmd)"] {
                    source.selector = bad.into();
                    assert!(!source.compatible(preset));
                }
            }
        }
    }
}
