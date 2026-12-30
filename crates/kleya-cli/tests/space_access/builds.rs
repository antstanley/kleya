//! A `kleya-spaced` of another build than `kleya`, on this host and on a Node.

use super::{
    hosts::{not_attached, FakeNode},
    Bench,
};

/// `kleya node update` does not send `kleya-spaced`, so it would change nothing here.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_whose_daemon_makes_no_copies_is_told_how_to_get_one_that_does() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    assert_eq!(member.mount_support, None);
    let attach = ["space", "attach", "alpha", "--node", "box-1", "--copy"];
    let args = [&attach[..], &["--ws", "main"]].concat();
    let (out, asked) = FakeNode::new(not_attached())
        .run(&bench, &member, &args)
        .await;
    let out = out.exits(2);
    assert!(asked.grants.is_empty());
    for command in [
        "`kleya cap update spaces --node box-1`",
        "`kleya node exec box-1 -- kleya space unmount alpha`",
        "`kleya space attach alpha --node box-1`",
    ] {
        assert!(out.stderr.contains(command), "{out:?}");
    }
    assert!(!out.stderr.contains("node update"), "{out:?}");
}
