//! `kleya space sign-commit`: what Git calls in place of `ssh-keygen -Y`.
//!
//! Git takes the path of one executable without arguments, so `kleya space exec` names `kleya`
//! itself, and [`with_shim_command`] adds the name of this command.

use super::{
    ask_local_space, builds, map_space_ipc_error, parse_space_name, parse_ws_name,
    read_bounded_file,
};
use crate::{clap_args::SignCommitArgs, output};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{remote::FILE_MAX, Error, Result};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{CommitVcs, SpaceIpcRequest, SpaceIpcResponse},
};
use std::{
    ffi::OsString,
    fs,
    io::{self, Read as _},
    path::PathBuf,
    process::Stdio,
};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Option with which Git begins every call of its signing program.
const OPERATION_OPTION: &str = "-Y";

const _: () = assert!(FILE_MAX > 0);

/// The arguments of this process, where a first argument `-Y` stands for
/// `space sign-commit -Y`.
#[must_use]
pub fn with_shim_command(mut arguments: Vec<OsString>) -> Vec<OsString> {
    if arguments
        .get(1)
        .is_some_and(|first| first == OPERATION_OPTION)
    {
        arguments.splice(1..1, ["space".into(), "sign-commit".into()]);
    }
    arguments
}

/// The path of the running `kleya`, without symbolic links, for `gpg.ssh.program`.
pub(super) fn program() -> Result<String> {
    let path = std::env::current_exe()?.canonicalize()?;
    debug_assert!(path.is_absolute());
    let path = path.into_os_string().into_string();
    path.map_err(|_| Error::ConfigInvalid {
        reason: "commits cannot be signed, because the path of kleya is not valid UTF-8".into(),
    })
}

/// Dispatch `kleya space sign-commit -Y <sign|verify|check-novalidate|find-principals>`.
pub(super) async fn run(args: &SignCommitArgs, cancel: &CancellationToken) -> Result<i32> {
    match args.operation.as_str() {
        "sign" => sign(args, cancel).await,
        "verify" | "check-novalidate" | "find-principals" => check(args).await,
        other => Err(Error::ConfigInvalid {
            reason: format!("unsupported ssh-keygen -Y operation '{other}'"),
        }),
    }
}

fn missing(what: &str) -> Error {
    Error::ConfigInvalid {
        reason: format!("sign-commit requires {what}"),
    }
}

/// Refuse an option that Git does not give for this operation, rather than leave it out.
fn refuse_option(is_given: bool, option: &str, operation: &str) -> Result<()> {
    if is_given {
        return Err(Error::ConfigInvalid {
            reason: format!("sign-commit does not support {option} with -Y {operation}"),
        });
    }
    Ok(())
}

/// Sign the payload with the key that `kleya-spaced` has for the workspace, in its memory only.
async fn sign(args: &SignCommitArgs, cancel: &CancellationToken) -> Result<i32> {
    refuse_option(!args.options.is_empty(), "-O", "sign")?;
    refuse_option(args.revocation_file.is_some(), "-r", "sign")?;
    let space = args.space.as_deref();
    let space = parse_space_name(space.ok_or_else(|| missing("--space or KLEYA_SPACE"))?)?;
    let workspace = args.ws.as_deref();
    let workspace = parse_ws_name(workspace.ok_or_else(|| missing("--ws or KLEYA_SPACE_WS"))?)?;
    let (payload, signature_file) = read_payload(args)?;
    assert!(payload.len() <= FILE_MAX);
    let request = SpaceIpcRequest::SignCommit {
        ipc_version: IPC_VERSION_V1,
        workspace: workspace.clone(),
        vcs: if args.namespace == "git" {
            CommitVcs::Git
        } else {
            CommitVcs::Jj
        },
        payload_b64: B64.encode(&payload),
    };
    let answer = ask_local_space(&space, &request, cancel).await;
    match builds::explained_answer(&space, None, answer, cancel).await? {
        SpaceIpcResponse::CommitSigned { sshsig_pem, .. } => {
            match signature_file {
                Some(path) => fs::write(path, &sshsig_pem)?,
                None => output::document(&sshsig_pem)?,
            }
            Ok(0)
        }
        SpaceIpcResponse::Error { code, reason } => {
            let (space, workspace) = (space.as_str(), workspace.as_str());
            Err(map_space_ipc_error(code, space, Some(workspace), reason))
        }
        _ => Err(Error::Io(io::Error::other(
            "unexpected response from SignCommit",
        ))),
    }
}

/// What is to be signed, and the file for its signature. Without one, that goes to stdout.
fn read_payload(args: &SignCommitArgs) -> Result<(Vec<u8>, Option<PathBuf>)> {
    if let Some(file) = args.files.first() {
        let mut signature_file = file.clone().into_os_string();
        signature_file.push(".sig");
        return Ok((
            read_bounded_file(file, FILE_MAX)?,
            Some(signature_file.into()),
        ));
    }
    let mut payload = Vec::new();
    io::stdin()
        .take(FILE_MAX as u64 + 1)
        .read_to_end(&mut payload)?;
    if payload.len() > FILE_MAX {
        return Err(Error::ConfigInvalid {
            reason: "sign-commit stdin payload exceeds 1 MiB limit".into(),
        });
    }
    Ok((payload, None))
}

/// Have `ssh-keygen` check a signature, with every option that Git has given.
async fn check(args: &SignCommitArgs) -> Result<i32> {
    refuse_option(args.agent_key, "-U", &args.operation)?;
    let status = check_command(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await?;
    Ok(status.code().unwrap_or(1))
}

fn check_command(args: &SignCommitArgs) -> Command {
    let mut command = Command::new("ssh-keygen");
    command.arg("-Y").arg(&args.operation);
    if let Some(file) = &args.key_file {
        command.arg("-f").arg(file);
    }
    command.arg("-n").arg(&args.namespace);
    if let Some(file) = &args.sig_file {
        command.arg("-s").arg(file);
    }
    if let Some(principal) = &args.principal {
        command.arg("-I").arg(principal);
    }
    for option in &args.options {
        command.arg("-O").arg(option);
    }
    if let Some(file) = &args.revocation_file {
        command.arg("-r").arg(file);
    }
    command.args(&args.files);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clap_args::{Cli, Cmd, SpaceCommand};
    use clap::Parser as _;

    fn arguments(line: &str) -> Vec<OsString> {
        with_shim_command(line.split(' ').map(OsString::from).collect())
    }

    /// Read `line` as `main` does.
    fn parsed(line: &str) -> std::result::Result<SignCommitArgs, clap::Error> {
        match Cli::try_parse_from(arguments(line))?.command {
            Cmd::Space {
                action: SpaceCommand::SignCommit(args),
            } => Ok(args),
            other => panic!("{line} is {other:?}"),
        }
    }

    #[test]
    fn only_a_first_argument_y_names_the_shim() {
        let added = arguments("kleya -Y sign -n git");
        assert_eq!(added, arguments("kleya space sign-commit -Y sign -n git"));
        assert_eq!(added.len(), 7);
        for other in ["kleya", "kleya list", "kleya list -Y", "kleya -y -Y sign"] {
            let unchanged: Vec<OsString> = other.split(' ').map(OsString::from).collect();
            assert_eq!(arguments(other), unchanged);
        }
    }

    /// The calls of `gpg-interface.c` in Git.
    #[test]
    fn git_calls_are_accepted_and_reach_ssh_keygen_whole() {
        let sign = parsed("kleya -Y sign -n git -f /tmp/key -U /tmp/buffer").unwrap();
        assert!(sign.agent_key);
        assert_eq!(sign.files, [PathBuf::from("/tmp/buffer")]);
        for call in [
            "-Y find-principals -f signers -n git -s sig -O verify-time=20261226120000",
            "-Y check-novalidate -n git -s sig -O verify-time=20261226120000",
            "-Y verify -f signers -n git -s sig -I a@b.c -O verify-time=1 -O print-pubkey -r krl",
        ] {
            // Git writes the option and its value as one word.
            let args = parsed(&format!("kleya {}", call.replace("-O ", "-O"))).unwrap();
            let command = check_command(&args);
            let passed: Vec<_> = command.as_std().get_args().collect();
            assert_eq!(passed.join(" ".as_ref()), call);
        }
    }

    #[tokio::test]
    async fn an_option_that_would_have_no_effect_is_refused() {
        assert!(parsed("kleya -Y verify -n git -z").is_err());
        for (call, option) in [
            ("sign -n git -Ohashalg=sha256", "-O"),
            ("sign -n git -r revoked", "-r"),
            ("verify -n git -U", "-U"),
            ("match-principals -n git", "match-principals"),
        ] {
            let args = parsed(&format!("kleya -Y {call}")).unwrap();
            let refused = run(&args, &CancellationToken::new()).await;
            let refused = refused.unwrap_err();
            assert!(matches!(refused, Error::ConfigInvalid { .. }), "{call}");
            assert!(refused.to_string().contains(option), "{refused}");
        }
    }

    #[test]
    fn the_program_is_an_absolute_path_without_links() {
        let path = PathBuf::from(program().unwrap());
        assert!(path.is_absolute());
        assert_eq!(path.canonicalize().unwrap(), path);
    }
}
