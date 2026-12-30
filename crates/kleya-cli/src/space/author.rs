//! The author of commits in a Space, as `space init` sets it and `space exec` reports it.

use super::map_space_err;
use crate::session;
use kleya_core::{Error, Result};
use space_core::model::{AuthorIdentity, SpaceName, WorkspaceName};
use std::path::Path;

/// What `kleya-spaced` replaces with the name of the workspace.
const WORKSPACE_PLACEHOLDER: &str = "{workspace}";

/// The author that a new Space gets: that of the options, or that of the user's Git settings.
pub(super) fn template_for_init(
    name: Option<String>,
    email: Option<String>,
) -> Result<Option<AuthorIdentity>> {
    match (name, email) {
        (Some(name), Some(email)) => {
            let author = AuthorIdentity::new(name, email);
            author.map(Some).map_err(map_space_err)
        }
        (None, None) => Ok(session::git_author().and_then(from_git)),
        _ => Err(Error::ConfigInvalid {
            reason: "--author-name and --author-email must be provided together".into(),
        }),
    }
}

/// The author in the Git settings of the user, if commits in a Space can have it.
///
/// The placeholder would be replaced there, and Git has it as it is.
fn from_git((name, email): (String, String)) -> Option<AuthorIdentity> {
    let is_literal = [&name, &email]
        .iter()
        .all(|field| !field.contains(WORKSPACE_PLACEHOLDER));
    is_literal
        .then(|| AuthorIdentity::new(name, email).ok())
        .flatten()
}

/// Line of `space init` about the author of commits in the Space that `config` is the file of.
///
/// It does not suggest another `init`, which would be refused.
pub(super) fn of_commits(author: Option<&AuthorIdentity>, config: &Path) -> String {
    author.map_or_else(
        || {
            format!(
                "no author: commits get an invented one, because there was neither one in the Git \
                 settings nor --author-name and --author-email; set author_template in {}",
                config.display()
            )
        },
        |author| {
            let (name, email) = (&author.author_name, &author.author_email);
            format!("commits are made as '{name} <{email}>'")
        },
    )
}

/// What to tell somebody who starts a program, if commits there have an author or a committer that
/// nobody has chosen, or a part of one. `variable` is what the program finds in its environment.
pub(super) fn invented_hint(
    variable: impl Fn(&str) -> Option<String>,
    space: &SpaceName,
    workspace: &WorkspaceName,
) -> Option<String> {
    let invented = AuthorIdentity::invented(space, workspace).ok()?;
    let named = |role: &str| {
        let name = variable(&format!("GIT_{role}_NAME"))?;
        Some((name, variable(&format!("GIT_{role}_EMAIL"))?))
    };
    let is_invented = |(name, email): &(String, String)| {
        *name == invented.author_name || *email == invented.author_email
    };
    let mut roles = [("author", "AUTHOR"), ("committer", "COMMITTER")].into_iter();
    let (role, (name, email)) =
        roles.find_map(|(role, of)| Some((role, named(of).filter(is_invented)?)))?;
    Some(format!(
        "commits get the invented {role} '{name} <{email}>'; to change that, set author_template \
         in ~/.config/kleya/spaces/{space}.json where the Space was made and mount or attach it \
         again, or sync the preset git"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_settings_are_taken_only_as_they_are() {
        let from = |name: &str, email: &str| from_git((name.to_owned(), email.to_owned()));
        let author = from("A B", "a@example.com").unwrap();
        assert_eq!(
            of_commits(Some(&author), Path::new("demo.json")),
            "commits are made as 'A B <a@example.com>'"
        );
        for (name, email) in [
            ("{workspace}", "a@example.com"),
            ("A", "{workspace}@example.com"),
            ("", "a@example.com"),
            ("A", "a b@example.com"),
            ("A\u{1b}", "a@example.com"),
        ] {
            assert_eq!(from(name, email), None, "{name:?} {email:?}");
        }
        let given = template_for_init(Some("{workspace}".into()), Some("a@b.c".into()));
        assert_eq!(given.unwrap().unwrap().author_name, "{workspace}");
        for half in [(Some("A".into()), None), (None, Some("a@b.c".into()))] {
            let refused = template_for_init(half.0, half.1);
            assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
        }
    }

    #[test]
    fn the_hint_is_for_an_author_or_committer_of_which_a_part_is_invented() {
        let space = SpaceName::new("demo").unwrap();
        let workspace = WorkspaceName::new("main").unwrap();
        let hint = |name: &str, email: &str| {
            let variable = |key: &str| match key {
                "GIT_AUTHOR_NAME" => Some(name.to_owned()),
                "GIT_AUTHOR_EMAIL" => Some(email.to_owned()),
                _ => None,
            };
            invented_hint(variable, &space, &workspace)
        };
        let (name, email) = ("kleya-space-main", "main@demo.kleya.invalid");
        for (name, email) in [(name, email), ("A", email), (name, "a@b.c")] {
            let told = hint(name, email).unwrap();
            assert!(
                told.contains(&format!("author '{name} <{email}>'")),
                "{told}"
            );
            assert!(told.contains("spaces/demo.json"), "{told}");
        }
        assert_eq!(hint("A", "a@b.c"), None);
        assert_eq!(invented_hint(|_| None, &space, &workspace), None);
        // Only the author was chosen.
        let half = |key: &str| {
            let is_author = key.starts_with("GIT_AUTHOR_");
            let chosen = if is_author { "A" } else { email };
            Some(chosen.to_owned())
        };
        let told = invented_hint(half, &space, &workspace).unwrap();
        assert!(
            told.contains(&format!("committer '{email} <{email}>'")),
            "{told}"
        );
    }
}
