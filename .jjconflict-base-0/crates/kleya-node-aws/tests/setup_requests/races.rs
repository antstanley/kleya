//! Two operators who set up the same account and region at the same time.

use crate::{
    fake::{FakeAws, Until, REGION},
    runs::check_complete,
};
use node_core::ProviderErrorCode;

/// Calls of a setup of an empty account that change something, and one more.
const WRITES_MAX: usize = 8;

/// Let `a` make `calls` calls, then `b` make `writes` changes, then finish `a` and then `b`.
/// Returns whether `a` had more calls to make than that.
async fn race(calls: usize, writes: usize) -> bool {
    let fake = FakeAws::default();
    fake.take_turns(&[
        ("a", Until::Calls(calls)),
        ("b", Until::Writes(writes)),
        ("a", Until::End),
        ("b", Until::End),
    ]);
    let run = |who| {
        let fake = fake.run(who);
        async move {
            let done = fake.setup(REGION).await;
            fake.end();
            done
        }
    };
    let (a, b) = tokio::join!(run("a"), run("b"));
    let case = format!("a paused after {calls} calls, b after {writes} changes");
    for done in [&a, &b] {
        // Who loses may be told so, but never that AWS failed.
        if let Err(err) = done {
            assert_eq!(err.code(), ProviderErrorCode::Conflict, "{case}: {err}");
        }
    }
    assert!(a.is_ok() || b.is_ok(), "{case}: {a:?} {b:?}");
    let own = fake.with(|world| world.calls.len());
    fake.setup(REGION).await.unwrap();
    check_complete(&fake, REGION);
    // Nobody makes a third key.
    fake.with(|world| assert!(world.keys.len() <= 2, "{case}"));
    calls < own
}

/// Every pause of the one run, against every pause of the other between two changes.
async fn races(writes: std::ops::Range<usize>) {
    for writes in writes {
        let mut calls = 0;
        while race(calls, writes).await {
            calls += 1;
        }
        assert!(calls > WRITES_MAX);
    }
}

#[tokio::test(start_paused = true)]
async fn two_setups_at_once_make_one_of_each_first_half() {
    races(0..WRITES_MAX / 2).await;
}

#[tokio::test(start_paused = true)]
async fn two_setups_at_once_make_one_of_each_second_half() {
    races(WRITES_MAX / 2..WRITES_MAX + 1).await;
}
