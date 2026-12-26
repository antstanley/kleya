//! Rules for the literal values of a server, which every harness must take as they are.

use super::limits::{LIBRARY_LITERAL_CHARS_MAX, LIBRARY_URL_CHARS_MAX};
use crate::config_invalid;
use kleya_core::{display_text::is_unsafe, Error, Result};
use std::net::{Ipv4Addr, Ipv6Addr};

/// Placeholder for the directory of a plugin.
pub const PLUGIN_ROOT: &str = "${PLUGIN_ROOT}";
/// Placeholder for the persistent data directory of a plugin.
pub const PLUGIN_DATA: &str = "${PLUGIN_DATA}";

/// Whether a literal may contain the two placeholders of a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placeholders {
    /// In `args`, `env` and `cwd` of a server that a plugin declares.
    Allowed,
    /// Everywhere else.
    Refused,
}

/// Accept a literal that no harness expands and that shows as it is.
///
/// The error names `what` and never quotes the value.
pub(super) fn check(what: &str, value: &str, placeholders: Placeholders) -> Result<()> {
    if value.chars().count() > LIBRARY_LITERAL_CHARS_MAX {
        return Err(config_invalid(format!(
            "{what} is longer than {LIBRARY_LITERAL_CHARS_MAX} characters"
        )));
    }
    if value.contains(is_unsafe) {
        return Err(config_invalid(format!(
            "{what} contains a control character"
        )));
    }
    let mut rest = value;
    while let Some(next) = rest.chars().next() {
        if placeholders == Placeholders::Allowed {
            let known = [PLUGIN_ROOT, PLUGIN_DATA];
            if let Some(after) = known.iter().find_map(|p| rest.strip_prefix(p)) {
                rest = after;
                continue;
            }
        }
        if is_expanded(rest) {
            return Err(config_invalid(format!(
                "{what} contains '{{{{', '{{env:', '{{file:' or a '$' before a name, which some \
                 harnesses replace"
            )));
        }
        rest = &rest[next.len_utf8()..];
    }
    Ok(())
}

/// Whether some harness replaces what `text` begins with.
fn is_expanded(text: &str) -> bool {
    ["{{", "{env:", "{file:"]
        .iter()
        .any(|p| text.starts_with(p))
        || text.strip_prefix('$').is_some_and(|name| {
            name.starts_with(|c: char| matches!(c, '{' | '_') || c.is_ascii_alphabetic())
        })
}

/// Replace the placeholders of a plugin once. What they are replaced by is not looked at again.
pub(super) fn expand(value: &str, root: &str, data: &str) -> String {
    assert!(root.starts_with('/') && data.starts_with('/'));
    let mut expanded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find("${PLUGIN_") {
        expanded.push_str(&rest[..at]);
        rest = &rest[at..];
        let (shown, length) = if rest.starts_with(PLUGIN_ROOT) {
            (root, PLUGIN_ROOT.len())
        } else if rest.starts_with(PLUGIN_DATA) {
            (data, PLUGIN_DATA.len())
        } else {
            ("$", 1)
        };
        expanded.push_str(shown);
        rest = &rest[length..];
    }
    expanded.push_str(rest);
    expanded
}

/// Whether the name of a header, variable or query parameter says that its value is secret.
pub(super) fn names_secret(name: &str) -> bool {
    const WHOLE: [&str; 3] = ["AUTHORIZATION", "PROXY_AUTHORIZATION", "COOKIE"];
    const LAST: [&str; 5] = ["TOKEN", "SECRET", "PASSWORD", "API_KEY", "PRIVATE_KEY"];
    let name = name.to_ascii_uppercase().replace('-', "_");
    WHOLE.contains(&name.as_str())
        || LAST.iter().any(|last| {
            name.strip_suffix(last)
                .is_some_and(|before| before.is_empty() || before.ends_with('_'))
        })
}

/// Accept `https://`, or `http://` with a loopback host, without user name, password or fragment
/// and without a secret in the query.
pub(super) fn check_url(url: &str) -> Result<()> {
    if url.chars().count() > LIBRARY_URL_CHARS_MAX {
        return Err(config_invalid(format!(
            "the url is longer than {LIBRARY_URL_CHARS_MAX} characters"
        )));
    }
    check("the url", url, Placeholders::Refused)?;
    let plain = |b: u8| b.is_ascii_graphic() && !b"\\\"<>^`{|}#".contains(&b);
    if !url.bytes().all(plain) {
        return Err(refused_url(
            "contains a fragment or a character that must be encoded",
        ));
    }
    let (rest, secure) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (rest, true),
        (_, Some(rest)) => (rest, false),
        _ => return Err(refused_url("does not begin with https:// or http://")),
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let loopback = check_authority(&rest[..end])?;
    if !secure && !loopback {
        return Err(refused_url(
            "needs https://, because its host is not a loopback address",
        ));
    }
    let query = rest[end..].split_once('?').map_or("", |(_, query)| query);
    for parameter in query.split(['&', ';']) {
        let name = parameter.split('=').next().unwrap_or_default();
        if names_secret(&percent_decoded(name)) {
            return Err(refused_url(
                "has a secret in its query. Use a header with a credential",
            ));
        }
    }
    Ok(())
}

fn refused_url(why: &str) -> Error {
    config_invalid(format!("the url {why}"))
}

/// Accept `host` or `host:port`, and return whether the host is a loopback address.
fn check_authority(authority: &str) -> Result<bool> {
    if authority.contains('@') {
        return Err(refused_url("contains a user name or password"));
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => rest
            .split_once(']')
            .ok_or_else(|| refused_url("has an invalid host"))?,
        None => authority.split_at(authority.find(':').unwrap_or(authority.len())),
    };
    let valid_port = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|b| b.is_ascii_digit()) && digits.parse::<u16>().is_ok_and(|p| p > 0)
        });
    if !valid_port {
        return Err(refused_url("has an invalid port"));
    }
    if authority.starts_with('[') {
        let address: Ipv6Addr = host
            .parse()
            .map_err(|_| refused_url("has an invalid IPv6 address"))?;
        return Ok(address.is_loopback());
    }
    let label = |part: &str| {
        !part.is_empty()
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    };
    if !host.split('.').all(label) {
        return Err(refused_url("has an invalid host"));
    }
    Ok(host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback()))
}

/// Decode `%XX`. Bytes that are not ASCII become `?`, which no secret name contains.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |offset: usize| {
            bytes
                .get(at + offset)
                .and_then(|b| char::from(*b).to_digit(16))
        };
        let byte = match (bytes[at], hex(1), hex(2)) {
            (b'%', Some(high), Some(low)) => {
                at += 2;
                u8::try_from(high * 16 + low).unwrap_or(b'?')
            }
            (byte, ..) => byte,
        };
        decoded.push(if byte.is_ascii() {
            char::from(byte)
        } else {
            '?'
        });
        at += 1;
    }
    debug_assert!(decoded.len() <= text.len());
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO: Placeholders = Placeholders::Refused;
    const YES: Placeholders = Placeholders::Allowed;

    #[test]
    fn literals_that_a_harness_expands_are_refused() {
        for good in [
            "",
            "$",
            "$1",
            "a$",
            "$$",
            "{a}",
            "{ {",
            "$(x)",
            "`x`",
            "{env",
            "cost: 5$ {}",
        ] {
            check("it", good, NO).unwrap();
        }
        for bad in [
            "{{x}}",
            "a{{",
            "{env:A}",
            "{file:a}",
            "$A",
            "$a",
            "$_",
            "${A}",
            "${",
            "$$A",
            "${PLUGIN_ROOT}",
            "a\0",
            "a\nb",
            "\u{1b}[2J",
            "\u{202e}",
        ] {
            assert!(check("it", bad, NO).is_err(), "{bad:?}");
        }
        for good in [
            "${PLUGIN_ROOT}/a",
            "${PLUGIN_DATA}${PLUGIN_ROOT}",
            "$${PLUGIN_ROOT}",
        ] {
            check("it", good, YES).unwrap();
        }
        for bad in [
            "${PLUGIN_ROOT",
            "${PLUGIN_ROOT:-a}",
            "${HOME}",
            "${PLUGIN_ROOT}$A",
        ] {
            assert!(check("it", bad, YES).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn literals_and_urls_are_bounded_and_never_quoted() {
        for length in [4_095, 4_096] {
            check("it", &"ä".repeat(length), NO).unwrap();
        }
        assert!(check("it", &"a".repeat(4_097), NO).is_err());
        let refused = check("it", "hunter2$A", NO).unwrap_err().to_string();
        assert!(!refused.contains("hunter2"), "{refused}");
        let url = |length: usize| format!("https://a/{}", "b".repeat(length - 10));
        for length in [2_047, 2_048] {
            check_url(&url(length)).unwrap();
        }
        assert!(check_url(&url(2_049)).is_err());
    }

    #[test]
    fn placeholders_are_replaced_once() {
        let expanded = expand("${PLUGIN_ROOT}:${PLUGIN_DATA}/a", "/r/${PLUGIN_DATA}", "/d");
        assert_eq!(expanded, "/r/${PLUGIN_DATA}:/d/a");
        assert_eq!(expand("$${PLUGIN_ROOT}", "/r", "/d"), "$/r");
        assert_eq!(expand("${PLUGIN_X} ä", "/r", "/d"), "${PLUGIN_X} ä");
    }

    #[test]
    fn names_of_secrets_are_recognised_by_their_last_words() {
        for secret in [
            "Authorization",
            "proxy-authorization",
            "COOKIE",
            "token",
            "GH_TOKEN",
            "x-api-key",
            "X_Api-Key",
            "db_password",
            "CLIENT-SECRET",
            "ssh_private_key",
            "_TOKEN",
        ] {
            assert!(names_secret(secret), "{secret}");
        }
        for public in [
            "",
            "TOKENS",
            "MAXTOKEN",
            "TOKEN_COUNT",
            "KEY",
            "X-Tenant",
            "Set-Cookie",
        ] {
            assert!(!names_secret(public), "{public}");
        }
    }

    #[test]
    fn urls_need_https_or_a_loopback_host() {
        for good in [
            "https://mcp.example.com/docs",
            "https://a",
            "https://a:443?x=1",
            "https://[::2]:1/",
            "http://localhost:80/a",
            "http://LOCALHOST",
            "http://127.1.2.3/",
            "http://[::1]:9/x",
            "https://a/b@c?d=e@f",
            "https://a/?page_token_count=1",
        ] {
            check_url(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in [
            "",
            "a",
            "ftp://a",
            "HTTPS://a",
            "https://",
            "https:///a",
            "https://u@a",
            "https://u:p@a",
            "https://a#b",
            "https://a b",
            "https://a/b c",
            "https://a/\"b",
            "https://a/ä",
            "https://a\\@b",
            "https://a:0",
            "https://a:65536",
            "https://a:+1",
            "https://a:",
            "https://-a",
            "https://a..b",
            "https://[::1",
            "https://[x]",
            "http://a",
            "http://127.0.0.1.example.com",
            "http://localhost.example.com",
            "http://127.1",
            "http://0.0.0.0",
            "http://[::]",
            "http://localhost@a",
            "https://ä",
            "https://a?token=1",
            "https://a/b?x=1&API-key=2",
            "https://a?x;access%5Ftoken=1",
            "https://a?%74oken",
            "https://a/${X}",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }
}
