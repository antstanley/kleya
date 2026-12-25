//! Branches that two hosts move at once, and that a user of `jj` or of Git brings together again.
//!
//! ```text
//! KLEYA_CONFLICTS=300 cargo test -p space-daemon --test daemon_e2e conflicts_resolved_in \
//!     -- --ignored --nocapture
//! ```
#![allow(clippy::print_stdout)] // The measurement prints its results.

use super::*;
use std::{collections::BTreeMap, time::Instant};

/// Conflicts that are made and resolved together.
const BATCH: usize = 10;

/// Who resolves a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tool {
    Jj,
    Git,
}

/// How a user resolves a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// `jj git import` first, which leaves the bookmark as it is in Git and brings the copy, and
    /// then a merge of these two.
    ImportThenMerge,
    /// A merge of the sides of the conflicted bookmark. `jj` does not export this until it has
    /// imported what is in Git, and that brings the conflict back once.
    MergeThenImport,
    /// A merge with Git.
    Git,
}

/// Both forms of a conflict, as `name form` for each one that a host shows. This imports nothing
/// from Git, because `jj` then takes the value there as the answer to the conflict.
/// [`FORMS_AFTER`] does, as a user would sooner or later.
const FORMS: &str = "
    jj bookmark list --conflicted --quiet -T 'name ++ \" jj\\n\"' | sort -u
    cd ../../repo/.git
    git for-each-ref --format='%(refname:lstrip=3) git' refs/heads/space-diverged";

const FORMS_AFTER: &str = "
    { jj bookmark list --conflicted --quiet -T 'name ++ \" jj\\n\"'
      jj git import --quiet
      jj bookmark list --conflicted --quiet -T 'name ++ \" jj\\n\"'
      jj bookmark list --quiet -T 'name ++ \" jj\\n\"' | sed -n '/^space-diverged/p'; } | sort -u
    cd ../../repo/.git
    git for-each-ref --format='%(refname:lstrip=3) git' refs/heads/space-diverged";

struct Pair {
    lab: Lab,
    hosts: [(Host, &'static str); 2],
}

impl Pair {
    /// Two hosts, each with a workspace of one repository that both tools use.
    async fn new(seed: u8) -> Self {
        let limit = Duration::from_hours(4);
        let lab = Lab {
            limit,
            ..Lab::new(seed)
        };
        let (a, b) = (lab.publisher().await, lab.publisher().await);
        a.attach("agent-1", false).await;
        a.attach("agent-2", false).await;
        a.sh(JJ_REPOSITORY).await;
        a.sh(
            "cd ws/agent-1; jj workspace add --quiet --name agent-2 -r topic ../agent-2/new
              cd ../agent-2; mv new/.jj new/one.txt .; rmdir new
              printf ../../../repo/.jj/repo > .jj/repo
              jj git export --quiet",
        )
        .await;
        a.release("agent-2").await;
        a.exchange().await;
        b.attach("agent-2", false).await;
        b.exchange().await;
        Self {
            lab,
            hosts: [(a, "agent-1"), (b, "agent-2")],
        }
    }

    async fn sh(&self, host: usize, script: &str) -> String {
        let (host, workspace) = &self.hosts[host];
        host.sh(&format!("cd ws/{workspace}\n{script}")).await
    }

    /// Two polls of each host.
    async fn exchange_twice(&self) {
        for _ in 0..2 {
            for (host, _) in &self.hosts {
                host.exchange().await;
            }
        }
        // For as long the kernel can go on by what it knew before.
        tokio::time::sleep(Duration::from_secs(4)).await;
    }

    /// The forms of each conflict that `host` shows.
    async fn forms(&self, host: usize, script: &str) -> BTreeMap<String, Vec<Tool>> {
        let mut forms: BTreeMap<String, Vec<Tool>> = BTreeMap::new();
        for line in self.sh(host, script).await.lines() {
            let (name, form) = line.rsplit_once(' ').unwrap();
            let name = name.trim_start_matches("space-diverged/");
            // `<branch>-<endpoint>`, or a bookmark of the name of such a copy.
            let name = name.split('-').next().unwrap().to_owned();
            let form = if form == "jj" { Tool::Jj } else { Tool::Git };
            forms.entry(name).or_default().push(form);
        }
        forms
    }
}

fn names(first: usize) -> Vec<String> {
    (first..first + BATCH).map(|n| format!("b{n}")).collect()
}

/// What a user runs after a change with one tool, so that the other one knows of it.
const fn told(by: Tool) -> &'static str {
    match by {
        Tool::Jj => "jj new --quiet topic; jj git export --quiet",
        Tool::Git => "jj git import --quiet",
    }
}

/// Give each of `names` a new commit of this host, and tell the other tool.
fn move_script(names: &[String], by: Tool, host: usize) -> String {
    let steps = names.iter().map(|name| match by {
        Tool::Jj => format!(
            "jj new --quiet {name} -m of-{host}-{name}; echo {name} > {name}-{host}
                 jj bookmark set --quiet {name} -r @\n"
        ),
        Tool::Git => format!(
            "git=../../repo/.git; blob=$(echo {name} | git -C $git hash-object -w --stdin)
                 tree=$({{ git -C $git ls-tree {name}
                           printf '100644 blob %s\\t{name}-{host}\\n' $blob
                        }} | git -C $git mktree)
                 git -C $git update-ref refs/heads/{name} \
                     $(git -C $git commit-tree $tree -p {name} -m of-{host}-{name})\n"
        ),
    });
    steps.collect::<String>() + told(by)
}

/// Merge both sides of each of `names`.
fn resolve_script(names: &[String], by: Way) -> String {
    let set = |name: &String| {
        format!("jj bookmark set --quiet {name} -r 'subject(exact:merged-{name})'\n")
    };
    let steps = names.iter().map(|name| match by {
        Way::ImportThenMerge => format!(
            "jj new --quiet {name} 'bookmarks(glob:\"space-diverged/{name}-*\")' \
                 -m merged-{name}\n{}",
            set(name)
        ),
        Way::MergeThenImport => format!(
            "jj new --quiet 'bookmarks(exact:\"{name}\")' -m merged-{name}\n{}",
            set(name)
        ),
        Way::Git => format!(
            "git=../../repo/.git
                 copy=$(git -C $git for-each-ref --format='%(refname)' \
                        'refs/heads/space-diverged/{name}-*')
                 tree=$(git -C $git merge-tree --write-tree {name} $copy)
                 git -C $git update-ref refs/heads/{name} \
                     $(git -C $git commit-tree $tree -p {name} -p $copy -m merged-{name})\n"
        ),
    });
    let steps: String = steps.collect();
    match by {
        Way::ImportThenMerge => format!("jj git import --quiet\n{steps}{}", told(Tool::Jj)),
        Way::MergeThenImport => {
            let again: String = names.iter().map(set).collect();
            format!("{steps}jj git import --quiet\n{again}{}", told(Tool::Jj))
        }
        Way::Git => steps + told(Tool::Git),
    }
}

/// What was wrong with a conflict, if anything.
#[derive(Debug, Default)]
struct Faults {
    /// A form that was missing before anybody resolved the conflict.
    not_shown: Vec<String>,
    /// A form that was left two polls after that.
    left: Vec<String>,
    /// A form that a later poll brought back.
    came_back: Vec<String>,
    /// A branch that lacks a commit of either host.
    lost: Vec<String>,
}

async fn run_batch(pair: &Pair, first: usize, faults: &mut Faults) {
    let names = names(first);
    let batch = first / BATCH;
    let (made_by, resolved_by) = match batch % 4 {
        0 => (Tool::Jj, Way::ImportThenMerge),
        1 => (Tool::Jj, Way::Git),
        2 => (Tool::Git, Way::MergeThenImport),
        _ => (Tool::Git, Way::Git),
    };
    let create = names.iter().map(|name| format!("{name} "));
    let create = format!(
        "jj bookmark create --quiet -r topic {}; jj git export --quiet",
        create.collect::<String>()
    );
    pair.sh(0, &create).await;
    pair.exchange_twice().await;
    for host in 0..2 {
        // The other host does the same before it hears of this.
        pair.sh(host, &move_script(&names, made_by, host)).await;
    }
    pair.exchange_twice().await;
    for host in 0..2 {
        let forms = pair.forms(host, FORMS).await;
        for name in &names {
            let shown = forms.get(name).cloned().unwrap_or_default();
            for form in [Tool::Jj, Tool::Git] {
                if !shown.contains(&form) {
                    let what = format!("{name} made by {made_by:?}: no {form:?} on host {host}");
                    faults.not_shown.push(what);
                }
            }
        }
    }
    let resolver = batch / 4 % 2;
    pair.sh(resolver, &resolve_script(&names, resolved_by))
        .await;
    pair.exchange_twice().await;
    for host in 0..2 {
        let forms = pair.forms(host, FORMS_AFTER).await;
        for name in &names {
            if let Some(left) = forms.get(name) {
                let what = format!("{name} made by {made_by:?}, resolved by {resolved_by:?}");
                faults.left.push(format!("{what}: {left:?} on host {host}"));
            }
            let log = format!("git -C ../../repo/.git log --format=%s {name}");
            let log = pair.sh(host, &log).await;
            for of in 0..2 {
                if !log.lines().any(|line| line == format!("of-{of}-{name}")) {
                    faults
                        .lost
                        .push(format!("{name} of host {of} on host {host}"));
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measures for about half an hour"]
async fn conflicts_resolved_in_one_form_end_in_the_other() {
    assert!(can_mount());
    let count = std::env::var("KLEYA_CONFLICTS").map_or(300, |count| count.parse().unwrap());
    let pair = Pair::new(0xBA).await;
    let (mut faults, since) = (Faults::default(), Instant::now());
    for first in (0..count).step_by(BATCH) {
        run_batch(&pair, first, &mut faults).await;
        let done = first + BATCH;
        println!("{done} conflicts, {:?}: {faults:?}", since.elapsed());
    }
    pair.exchange_twice().await;
    for host in 0..2 {
        let forms = pair.forms(host, FORMS_AFTER).await;
        let back = forms.keys().filter(|name| {
            let is_left = |left: &String| left.starts_with(&format!("{name} "));
            !faults.left.iter().any(is_left)
        });
        faults.came_back.extend(back.cloned());
    }
    println!("in the end: {faults:?}");
    assert!(faults.left.is_empty() && faults.came_back.is_empty() && faults.lost.is_empty());
    let Pair { hosts, lab } = pair;
    for (host, _) in hosts {
        host.stop().await;
    }
    drop(lab);
}
