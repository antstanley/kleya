//! What is said of an empty workspace on a Node.

use super::{
    hosts::{not_attached, FakeNode},
    Bench,
};
use space_core::model::{
    CheckoutState, RepositoryContent, SpaceIpcResponse, VcsMode, WorkspaceCheckout, WorkspaceName,
};

fn checkouts(state: Option<CheckoutState>) -> SpaceIpcResponse {
    let workspace = WorkspaceName::new("agent-1").unwrap();
    let named = state.map(|state| WorkspaceCheckout { workspace, state });
    SpaceIpcResponse::Checkouts {
        mountpoint: "/home/dev/space/alpha".into(),
        vcs: VcsMode::Both,
        repository: RepositoryContent::Filled,
        branch: Some("main".into()),
        workspaces: named.into_iter().collect(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_enters_an_empty_workspace_on_a_node_is_told_how_to_begin() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    let commands: [&[&str]; 3] = [
        &[
            "space", "attach", "alpha", "--node", "box-1", "--ws", "agent-1",
        ],
        &[
            "node", "harness", "box-1", "--space", "alpha", "--ws", "agent-1", "--", "true",
        ],
        &["--space", "alpha", "--ws", "agent-1"],
    ];
    let says = "workspace 'agent-1' is empty: git and jj find no repository in it yet. To check \
                out 'main' there, run: kleya node exec ";
    let run = "-- kleya space ws attach alpha agent-1 --from main\n";
    for (state, is_told) in [(Some(CheckoutState::Empty), true), (None, false)] {
        for (at, args) in commands.iter().enumerate() {
            let is_launch = at == 2;
            let mut node = FakeNode::new(not_attached());
            node.checkouts = checkouts(state);
            let (out, asked) = if is_launch {
                node.launch(&bench, &member, args).await
            } else {
                node.run(&bench, &member, args).await
            };
            assert_eq!(asked.checkouts, 1, "{args:?}: {out:?}");
            assert_eq!(out.stderr.contains(says), is_told, "{args:?}: {out:?}");
            assert_eq!(out.stderr.contains(run), is_told, "{args:?}: {out:?}");
        }
    }
}
