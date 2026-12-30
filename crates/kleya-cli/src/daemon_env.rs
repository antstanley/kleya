//! Which variables of its environment `kleya` gives to a daemon that it starts.
//!
//! A daemon runs for longer than the shell, the script or the harness in which somebody has used
//! `kleya`. These can have secrets, such as the `NPM_TOKEN` that a program on a Node gets with
//! `--preset`. Kept by a daemon, such a value would outlive its end.
//!
//! So a daemon gets only the variables that it, the libraries in it, or the programs that it starts
//! read. `docs/configuration.md` has the same list with the reasons.

use kleya_core::limits::MALLOC_ARENAS_VARIABLE;
use std::ffi::OsString;
use tokio::process::Command;

/// Variables by their whole name.
const NAMES: [&str; 28] = [
    // Where the state, the settings and the logins of the user are, and who that is.
    "HOME",
    "LOGNAME",
    "TMPDIR",
    "USER",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    // Where `git`, `jj` and the program of a `credential_process` are. The daemons leave out
    // directories that others can write to, and those of a project.
    "PATH",
    // The way to the service manager of the user, and to a key store on Linux.
    "DBUS_SESSION_BUS_ADDRESS",
    // The network.
    "ALL_PROXY",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "all_proxy",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    // Language of what programs say that a daemon starts.
    "LANG",
    // How a daemon runs.
    MALLOC_ARENAS_VARIABLE,
    "RUST_LOG",
    "KLEYA_ALLOW_REVISION_MISMATCH",
    "KLEYA_AWS_ENDPOINT_URL",
    // The name of a keychain, with which `aws-vault` finds the logins as a `credential_process`.
    "AWS_VAULT_KEYCHAIN_NAME",
    // The AWS SDK takes this for `AWS_SECRET_ACCESS_KEY`.
    "SECRET_ACCESS_KEY",
];

/// Variables by the start of their name.
const PREFIXES: [&str; 2] = ["AWS_", "LC_"];

/// What the name of a secret has in it.
const SECRET_WORDS: [&str; 5] = ["KEY", "PASSPHRASE", "PASSWORD", "SECRET", "TOKEN"];

/// Variables with `AWS_` that are named like a secret, and that the AWS SDK reads.
///
/// `kleya-spaced` reaches the bucket of a Space with them, also if they came with `--preset aws`.
/// Those are temporary, so AWS ends them, whoever still has them.
const AWS_LOGIN: [&str; 6] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    // The path of a file, as in a pod of EKS.
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    // The path of a file.
    "AWS_WEB_IDENTITY_TOKEN_FILE",
];

/// Give `daemon` those of the variables in `environment` that daemons need, and no others.
pub(crate) fn pass_on(
    daemon: &mut Command,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) {
    daemon.env_clear();
    let environment = environment.into_iter();
    daemon.envs(environment.filter(|(name, _)| name.to_str().is_some_and(is_passed_on)));
}

fn is_passed_on(name: &str) -> bool {
    if NAMES.contains(&name) || AWS_LOGIN.contains(&name) {
        return true;
    }
    let is_secret = SECRET_WORDS.iter().any(|word| name.contains(word));
    !is_secret && PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::secrets::{is_credential_variable, AGENT_VARIABLES};

    fn passed<'a>(names: &[&'a str]) -> Vec<&'a str> {
        let mut daemon = Command::new("kleyad");
        daemon.env("SET_BEFORE", "marker");
        pass_on(
            &mut daemon,
            names.iter().map(|name| (name.into(), "value".into())),
        );
        let given: Vec<_> = daemon.as_std().get_envs().collect();
        assert!(given
            .iter()
            .all(|(_, value)| *value == Some("value".as_ref())));
        let is_given = |name: &&str| given.iter().any(|(it, _)| *it == *name);
        let passed: Vec<_> = names.iter().copied().filter(is_given).collect();
        assert_eq!(passed.len(), given.len());
        passed
    }

    #[test]
    fn a_daemon_gets_no_secret_of_another_program() {
        let secrets = [
            "NPM_TOKEN",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "CLOUDFLARE_API_TOKEN",
            "AZURE_CLIENT_SECRET",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
            "DATABASE_URL",
            "KLEYA_MCP_DOCS__AUTHORIZATION",
            "OP_SERVICE_ACCOUNT_TOKEN",
            "SSH_AUTH_SOCK",
            // An API key of Bedrock, and what somebody has named like a variable of AWS.
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_OTHER_PASSWORD",
            "AWS_VAULT_FILE_PASSPHRASE",
        ];
        assert_eq!(passed(&secrets), [""; 0]);
        assert_eq!(passed(AGENT_VARIABLES), [""; 0]);
    }

    #[test]
    fn a_daemon_gets_nothing_that_changes_the_programs_that_it_starts() {
        let names = [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "GIT_DIR",
            "GIT_CONFIG_GLOBAL",
            "JJ_CONFIG",
            "BASH_ENV",
            "ENV",
            "KLEYA_RUNTIME_DIR",
            "npm_config_prefix",
            "PATH_OF_MINE",
            "",
        ];
        assert_eq!(passed(&names), [""; 0]);
    }

    #[test]
    fn a_daemon_gets_what_it_and_its_libraries_read() {
        assert_eq!(passed(&NAMES), NAMES);
        assert_eq!(passed(&AWS_LOGIN), AWS_LOGIN);
        // Those that the AWS SDK reads.
        let aws = [
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_ROLE_ARN",
            "AWS_ROLE_SESSION_NAME",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
            "AWS_VAULT_KEYCHAIN_NAME",
            "AWS_EC2_METADATA_DISABLED",
            "AWS_ENDPOINT_URL",
            "AWS_ENDPOINT_URL_S3",
            "AWS_LOGIN_CACHE_DIRECTORY",
            "AWS_MAX_ATTEMPTS",
            "AWS_USE_FIPS_ENDPOINT",
            "LC_ALL",
            "LC_CTYPE",
        ];
        assert_eq!(passed(&aws), aws);
    }

    /// A new name must not let a stored secret through.
    #[test]
    fn only_logins_of_aws_are_named_like_a_secret() {
        let named = NAMES.iter().filter(|name| is_credential_variable(name));
        assert_eq!(named.collect::<Vec<_>>(), [&"SECRET_ACCESS_KEY"]);
    }

    #[test]
    fn a_name_that_is_no_text_is_not_passed_on() {
        use std::os::unix::ffi::OsStringExt as _;
        let mut daemon = Command::new("kleyad");
        let name = OsString::from_vec(b"AWS_\xff".to_vec());
        pass_on(&mut daemon, [(name, "value".into())]);
        assert_eq!(daemon.as_std().get_envs().count(), 0);
    }
}
