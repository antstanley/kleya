//! The values that a host gets for its programs, which are only ever kept in memory.

use super::{is_credential_variable, AGENT_VARIABLES};
use crate::{
    error::{Error, Result},
    limits::{IPC_FRAME_BYTES_MAX, RUN_CREDENTIALS_BYTES_MAX},
    sources::unique_map,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, io};
use zeroize::Zeroize as _;

/// Values for environment variables, and when they end. Its memory is wiped when it is dropped.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPacket {
    /// Unix time in seconds at which the packet was made. A later one replaces an earlier one.
    pub generation: u64,
    /// Unix time in seconds from which on the values are not used.
    pub expires: u64,
    /// Value of each variable.
    #[serde(deserialize_with = "unique_map")]
    pub values: BTreeMap<String, String>,
}

impl fmt::Debug for SessionPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The variables, and none of their values.
        f.debug_struct("SessionPacket")
            .field("generation", &self.generation)
            .field("expires", &self.expires)
            .field("variables", &self.values.keys())
            .finish_non_exhaustive()
    }
}

impl Drop for SessionPacket {
    fn drop(&mut self) {
        self.generation.zeroize();
        self.expires.zeroize();
        for value in self.values.values_mut() {
            value.zeroize();
        }
        self.values.clear();
    }
}

impl SessionPacket {
    /// Refuse a packet that cannot be the environment of one run at the Unix time `now`.
    ///
    /// The error never repeats a variable or a value, because either can be the secret.
    pub fn check_for_run(&self, now: u64) -> Result<()> {
        let refused = |reason: &str| {
            Err(Error::ConfigInvalid {
                reason: reason.to_owned(),
            })
        };
        if self.values.is_empty() {
            return refused("the packet has no secret");
        }
        if !self.values.keys().all(|it| is_credential_variable(it)) {
            return refused("the packet has a variable that a secret may not have");
        }
        let is_login = |name: &&String| AGENT_VARIABLES.contains(&name.as_str());
        if self.values.keys().filter(is_login).count() > 1 {
            return refused("the packet has two logins of an agent");
        }
        let is_value = |value: &String| !value.trim().is_empty() && !value.contains('\0');
        if !self.values.values().all(is_value) {
            return refused("the packet has a value that no variable can have");
        }
        if self.expires <= now {
            return refused("the packet has ended");
        }
        if self.encoded_bytes()? > RUN_CREDENTIALS_BYTES_MAX {
            return refused("the packet is too large");
        }
        Ok(())
    }

    /// Length of the packet in JSON. Leaves no copy of the values behind.
    fn encoded_bytes(&self) -> Result<usize> {
        let mut count = Count(0);
        serde_json::to_writer(&mut count, self).map_err(io::Error::other)?;
        assert!(count.0 > 0);
        Ok(count.0)
    }
}

/// Room for what is around a packet on its way to a Node, such as its identifier and the binding.
const ENVELOPE_BYTES_MAX: usize = 4_096;
const _: () = assert!(
    (RUN_CREDENTIALS_BYTES_MAX + ENVELOPE_BYTES_MAX).div_ceil(3) * 4 + ENVELOPE_BYTES_MAX
        < IPC_FRAME_BYTES_MAX
);

struct Count(usize);

impl io::Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The variables that would give a program a second login beside the one in `env`.
pub fn other_logins(env: &BTreeMap<String, String>) -> impl Iterator<Item = &'static str> + '_ {
    let is_set = |name: &&str| env.contains_key(*name);
    let has_login = AGENT_VARIABLES.iter().any(is_set);
    let others = AGENT_VARIABLES.iter().copied();
    others.filter(move |name| has_login && !env.contains_key(*name))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MARKER: &str = "marker-value-0815";

    fn packet(values: &[(&str, &str)]) -> SessionPacket {
        let owned = |(name, value): &(&str, &str)| ((*name).to_owned(), (*value).to_owned());
        SessionPacket {
            generation: 1,
            expires: 100,
            values: values.iter().map(owned).collect(),
        }
    }

    #[test]
    fn debug_output_has_no_value() {
        let shown = format!("{:?}", packet(&[("NPM_TOKEN", MARKER)]));
        assert!(shown.contains("NPM_TOKEN"), "{shown}");
        assert!(!shown.contains("marker"), "{shown}");
    }

    #[test]
    fn one_bad_variable_or_value_refuses_the_whole_packet() {
        let good = ("NPM_TOKEN", MARKER);
        assert!(packet(&[good]).check_for_run(1).is_ok());
        assert!(packet(&[good, ("GIT_AUTHOR_NAME", "A")])
            .check_for_run(1)
            .is_ok());
        for bad in [
            ("PATH", "/x"),
            ("LD_PRELOAD", "/x"),
            ("KLEYA_RUNTIME_DIR", "/x"),
            ("HOME", "/x"),
            ("GIT_SSH_COMMAND", "x"),
            (MARKER, "x"),
            ("DOCS_TOKEN", ""),
            ("DOCS_TOKEN", " "),
            ("DOCS_TOKEN", "a\0b"),
        ] {
            let refusal = packet(&[good, bad]).check_for_run(1).unwrap_err();
            assert!(!refusal.to_string().contains("marker"), "{refusal}");
        }
        assert!(packet(&[]).check_for_run(1).is_err());
        let logins = [("CODEX_API_KEY", "a"), ("ANTHROPIC_API_KEY", "b")];
        assert!(packet(&logins).check_for_run(1).is_err());
    }

    #[test]
    fn a_packet_ends_at_its_time() {
        for (now, is_used) in [(99, true), (100, false), (101, false)] {
            let packet = packet(&[("NPM_TOKEN", "x")]);
            assert_eq!(packet.check_for_run(now).is_ok(), is_used, "{now}");
        }
    }

    #[test]
    fn a_packet_of_a_run_has_a_largest_size() {
        let empty = packet(&[("NPM_TOKEN", "")]).encoded_bytes().unwrap();
        for (bytes, fits) in [
            (RUN_CREDENTIALS_BYTES_MAX - 1, true),
            (RUN_CREDENTIALS_BYTES_MAX, true),
            (RUN_CREDENTIALS_BYTES_MAX + 1, false),
        ] {
            let packet = packet(&[("NPM_TOKEN", &"x".repeat(bytes - empty))]);
            assert_eq!(serde_json::to_vec(&packet).unwrap().len(), bytes);
            assert_eq!(packet.check_for_run(1).is_ok(), fits, "{bytes}");
        }
    }

    #[test]
    fn a_packet_names_each_variable_once_and_nothing_else() {
        let read = |json: &str| serde_json::from_str::<SessionPacket>(json).is_ok();
        assert!(read(
            r#"{"generation":1,"expires":2,"values":{"A_KEY":"x"}}"#
        ));
        for bad in [
            r#"{"generation":1,"expires":2,"values":{"A_KEY":"x","A_KEY":"y"}}"#,
            r#"{"generation":1,"expires":2,"values":{},"more":1}"#,
            r#"{"generation":1,"values":{}}"#,
        ] {
            assert!(!read(bad), "{bad}");
        }
    }

    #[test]
    fn a_login_is_the_only_one() {
        let of = |names: &[&str]| -> Vec<&str> {
            let env = names.iter().map(|name| ((*name).to_owned(), String::new()));
            other_logins(&env.collect()).collect()
        };
        assert_eq!(of(&["GH_TOKEN"]).len(), 0);
        assert_eq!(
            of(&["CLAUDE_CODE_OAUTH_TOKEN", "GH_TOKEN"]),
            ["ANTHROPIC_API_KEY", "CODEX_API_KEY", "OPENAI_API_KEY"]
        );
    }
}
