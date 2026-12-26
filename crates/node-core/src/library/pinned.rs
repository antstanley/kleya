//! Whether a command that fetches a program names one exact version of it.
//!
//! This prevents accidents. It does not see through a shell script or another launcher.

/// Whether `command` fetches a program that `args` does not pin.
pub(super) fn is_floating(command: &str, args: &[String]) -> bool {
    let program = command.rsplit('/').next().unwrap_or(command);
    let floats = |subcommand, is_exact| {
        after(args, subcommand).is_some_and(|args| !is_pinned(args, is_exact))
    };
    match program {
        "npx" | "bunx" => !is_pinned(args, is_exact_npm),
        "uvx" => !is_pinned(args, is_exact_python),
        "pnpm" => floats("dlx", is_exact_npm),
        "pipx" => floats("run", is_exact_python),
        "docker" | "podman" => {
            after(args, "run").is_some_and(|args| !args.iter().any(|arg| has_image_digest(arg)))
        }
        _ => false,
    }
}

/// What follows `subcommand`, if that is the one that `args` names.
///
/// A word behind an option can be the value of the option, so the search goes on behind it.
fn after<'a>(args: &'a [String], subcommand: &str) -> Option<&'a [String]> {
    let mut behind_option = false;
    for (at, arg) in args.iter().enumerate() {
        if arg == subcommand {
            return args.get(at + 1..);
        }
        let is_option = arg.starts_with('-');
        if !is_option && !behind_option {
            return None;
        }
        behind_option = is_option && !arg.contains('=');
    }
    None
}

/// Whether each package that `args` names is exact. There must be at least one.
///
/// Options behind the first other argument belong to the program and name no package.
fn is_pinned(args: &[String], is_exact: fn(&str) -> bool) -> bool {
    const OPTIONS: [&str; 4] = ["--package", "-p", "--from", "--spec"];
    let mut packages = Vec::new();
    let mut at = 0;
    while at < args.len() {
        let (option, value) = match args[at].split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (args[at].as_str(), None),
        };
        if OPTIONS.contains(&option) {
            if value.is_none() {
                at += 1;
            }
            // An option without a value names no exact package.
            packages.push(value.or(args.get(at).map(String::as_str)).unwrap_or(""));
        } else if !option.starts_with('-') {
            if packages.is_empty() {
                packages.push(args[at].as_str());
            }
            break;
        }
        at += 1;
    }
    !packages.is_empty() && packages.into_iter().all(is_exact)
}

/// `name@1.2.3` or `@scope/name@1.2.3`, with an optional prerelease or build.
fn is_exact_npm(package: &str) -> bool {
    let Some((name, version)) = package.rsplit_once('@') else {
        return false;
    };
    let part = |text: &str| {
        text.starts_with(|c: char| c.is_ascii_alphanumeric())
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    };
    let named = match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| part(scope) && part(name)),
        None => part(name),
    };
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let suffix = &version[core.len()..];
    let numbers: Vec<_> = core.split('.').collect();
    named
        && numbers.len() == 3
        && numbers
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && suffix.len() != 1
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.+".contains(&b))
}

/// `name==1.2.3` or `name@1.2.3`, with optional extras behind the name.
fn is_exact_python(package: &str) -> bool {
    let Some((name, version)) = package.split_once("==").or_else(|| package.split_once('@')) else {
        return false;
    };
    let (name, extras) = match name.split_once('[') {
        Some((name, extras)) => (name, extras.strip_suffix(']')),
        None => (name, Some("")),
    };
    let word = |text: &str, more: &[u8]| {
        text.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b) || more.contains(&b))
    };
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && word(name, b"")
        && extras.is_some_and(|extras| word(extras, b","))
        && version.starts_with(|c: char| c.is_ascii_digit())
        && word(version, b"!+")
}

/// Whether an argument ends with `@sha256:` and 64 hexadecimal digits.
fn has_image_digest(arg: &str) -> bool {
    arg.rsplit_once("@sha256:").is_some_and(|(image, digest)| {
        !image.is_empty() && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn floating(line: &str) -> bool {
        let mut words = line.split(' ').map(str::to_owned);
        let command = words.next().unwrap();
        is_floating(&command, &words.collect::<Vec<_>>())
    }

    #[test]
    fn exact_versions_are_pinned() {
        for pinned in [
            "npx -y @example/issues-mcp@2.1.0",
            "npx a@1.2.3-rc.1+build b",
            "/usr/bin/npx a@1.2.3",
            "bunx --package=a@1.2.3 tool",
            "npx -p a@1.2.3 --package b@0.0.1 tool",
            "pnpm --silent dlx a@1.2.3",
            "uvx ruff==0.4",
            "uvx ruff[a,b]@0.4.1rc1",
            "uvx --from a==1!2.0+local a",
            "pipx run --spec a==1.0 a",
            "node server.js",
            "pnpm run x",
            "docker compose up",
            "./bin/server",
        ] {
            assert!(!floating(pinned), "{pinned}");
        }
        let digest = "a".repeat(64);
        assert!(!floating(&format!(
            "docker run -i img:1@sha256:{digest} serve"
        )));
        assert!(!floating(&format!(
            "podman --log-level=error run img@sha256:{digest}"
        )));
    }

    #[test]
    fn an_option_cannot_hide_the_package() {
        let digest = "a".repeat(64);
        for pinned in [
            "npx -y a@1.2.3 -p 8080",
            "uvx a==1.0 --from x",
            "pnpm --dir /x dlx a@1.2.3",
            "docker compose run x",
            "pnpm --silent run x",
            &format!("docker --context b run img@sha256:{digest}"),
        ] {
            assert!(!floating(pinned), "{pinned}");
        }
        for loose in [
            "npx evil -p a@1.2.3",
            "npx -y evil --package=a@1.2.3",
            "uvx evil --from a==1.0",
            "pipx run evil --spec a==1.0",
            "pnpm --dir /x dlx evil",
            "pipx --log-level x run evil",
            "docker --context b run img",
            "podman --log-level error run img",
        ] {
            assert!(floating(loose), "{loose}");
        }
    }

    #[test]
    fn everything_else_floats() {
        for loose in [
            "npx",
            "npx -y",
            "npx a",
            "npx a@latest",
            "npx a@1",
            "npx a@1.2",
            "npx a@^1.2.3",
            "npx a@1.2.x",
            "npx a@1.2.3-",
            "npx @1.2.3",
            "npx user/repo@1.2.3",
            "npx _a@1.2.3",
            "npx a:b@1.2.3",
            "npx @a@1.2.3",
            "npx @a/_b@1.2.3",
            "npx github:user/repo@1.2.3",
            "npx -p a@1.2.3 -p b tool",
            "npx --package",
            "pnpm dlx a",
            "uvx ruff",
            "uvx ruff>=1",
            "uvx ruff==1.*",
            "uvx ruff@latest",
            "uvx ruff[a==1",
            "uvx --from git+https://example.com/a@1 a",
            "pipx run a",
            "docker run img:1.2.3",
            "docker run img@sha256:abc",
        ] {
            assert!(floating(loose), "{loose}");
        }
        assert!(floating(&format!(
            "docker run img@sha256:{}",
            "g".repeat(64)
        )));
        assert!(floating(&format!("docker run @sha256:{}", "a".repeat(64))));
        assert!(floating(&format!(
            "docker run img@sha256:{}",
            "a".repeat(65)
        )));
    }
}
