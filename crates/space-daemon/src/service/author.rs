//! Who the author of commits in a workspace is.

use space_core::{
    model::{AuthorIdentity, SpaceConfig, WorkspaceName},
    Result,
};
use std::collections::BTreeMap;

/// What a template has in place of the name of the workspace.
const WORKSPACE_PLACEHOLDER: &str = "{workspace}";

/// The author that the Space has for `workspace`, or an invented one.
pub(super) fn space_author(
    config: &SpaceConfig,
    workspace: &WorkspaceName,
) -> Result<AuthorIdentity> {
    let Some(template) = &config.author_template else {
        return AuthorIdentity::invented(&config.space_name, workspace);
    };
    let filled = |field: &str| field.replace(WORKSPACE_PLACEHOLDER, workspace.as_str());
    AuthorIdentity::new(
        filled(&template.author_name),
        filled(&template.author_email),
    )
}

/// Variables that name the author and committer for Git and `jj`.
///
/// Each comes from the `git` preset in `credentials`, or else from `author`. The operator can
/// leave out any variable of the preset. The one of the other role stands in for it, so that one
/// commit does not name two people.
pub(super) fn author_env(
    credentials: &BTreeMap<String, String>,
    author: &AuthorIdentity,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (field, of_space, jj) in [
        ("NAME", &author.author_name, "JJ_USER"),
        ("EMAIL", &author.author_email, "JJ_EMAIL"),
    ] {
        let variable = |role: &str| format!("GIT_{role}_{field}");
        let synced = |role: &str| credentials.get(&variable(role));
        let (by_author, by_committer) = (synced("AUTHOR"), synced("COMMITTER"));
        let written = by_author.or(by_committer).unwrap_or(of_space);
        let committed = by_committer.or(by_author).unwrap_or(of_space);
        env.insert(variable("AUTHOR"), written.clone());
        env.insert(variable("COMMITTER"), committed.clone());
        env.insert(jj.to_owned(), written.clone());
    }
    debug_assert_eq!(env.len(), 6);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(synced: &[(&str, &str)]) -> [String; 6] {
        let owned = |(name, value): &(&str, &str)| ((*name).to_owned(), (*value).to_owned());
        let space = AuthorIdentity::new("Space", "space@example.com").unwrap();
        let mut env = author_env(&synced.iter().map(owned).collect(), &space);
        [
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "JJ_USER",
            "JJ_EMAIL",
        ]
        .map(|name| env.remove(name).unwrap())
    }

    #[test]
    fn each_field_comes_from_the_preset_or_else_from_the_space() {
        let space = "space@example.com";
        assert_eq!(names(&[]), ["Space", space, "Space", space, "Space", space]);
        let name = [("GIT_AUTHOR_NAME", "A"), ("GIT_COMMITTER_NAME", "A")];
        assert_eq!(names(&name), ["A", space, "A", space, "A", space]);
        let email = [("GIT_COMMITTER_EMAIL", "a@b.c")];
        let expected = ["Space", "a@b.c", "Space", "a@b.c", "Space", "a@b.c"];
        assert_eq!(names(&email), expected);
        let both = [("GIT_AUTHOR_NAME", "A"), ("GIT_COMMITTER_NAME", "C")];
        assert_eq!(names(&both), ["A", space, "C", space, "A", space]);
        // Nothing else is taken from the packet here.
        let mut other = [("GIT_SSH_COMMAND", "x"), ("JJ_USER", "x")];
        assert_eq!(names(&other), names(&[]));
        other.reverse();
        assert_eq!(names(&other), names(&[]));
    }
}
