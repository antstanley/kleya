#![allow(clippy::unwrap_used)]

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn begun() -> Arc<Move> {
    Arc::new(Move::new(None, Progress::new("/place".into())))
}

fn state_of(answer: &SpaceIpcResponse) -> StoreMoveState {
    match answer {
        SpaceIpcResponse::StoreMove { state, .. } => *state,
        other => panic!("{other:?}"),
    }
}

/// A disk that takes a minute for whatever it is asked, unless the move is stopped.
async fn slowly(work: Arc<Move>, was_stopped: Arc<AtomicBool>) -> Result<()> {
    let slow = [
        StoreMoveState::Checking,
        StoreMoveState::Copying,
        StoreMoveState::Comparing,
        StoreMoveState::Deleting,
    ];
    for state in slow {
        work.progress.show(state);
        for _ in 0..600 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if work.progress.stopped_by().is_some() {
                was_stopped.store(true, Ordering::SeqCst);
                return Err(busy());
            }
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_move_answers_in_time_in_each_state() {
    let work = begun();
    let was_stopped = Arc::new(AtomicBool::new(false));
    let slow = slowly(Arc::clone(&work), Arc::clone(&was_stopped));
    let carried = Arc::clone(&work);
    let task = tokio::spawn(async move { carried.carry_out(slow).await });
    let mut seen = Vec::new();
    let end = loop {
        let _following = work.follow();
        let asked = Instant::now();
        let end = work.wait().await;
        assert!(asked.elapsed() < Duration::from_secs(STORE_MOVE_ANSWER_SECONDS));
        if let Some(end) = end {
            break end;
        }
        seen.push(state_of(&work.progress.answer()));
    };
    seen.dedup();
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(state_of(&end), StoreMoveState::Done);
    assert!(!was_stopped.load(Ordering::SeqCst));
    task.await.unwrap();
}

/// Ask once, and again after `pause`. Returns whether the move was given up meanwhile.
async fn is_given_up_after(pause: Duration) -> bool {
    let work = begun();
    let was_stopped = Arc::new(AtomicBool::new(false));
    let slow = slowly(Arc::clone(&work), Arc::clone(&was_stopped));
    let carried = Arc::clone(&work);
    let task = tokio::spawn(async move { carried.carry_out(slow).await });
    let following = work.follow();
    // An open request keeps the move alive, however long it takes.
    tokio::time::sleep(ABANDONED * 2).await;
    assert!(!work.has_ended());
    drop(following);
    tokio::time::sleep(pause).await;
    let _following = work.follow();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let is_given_up = work.has_ended();
    assert_eq!(was_stopped.load(Ordering::SeqCst), is_given_up);
    if let Some(end) = work.wait().await {
        assert_eq!(state_of(&end), StoreMoveState::Cancelled);
    }
    task.abort();
    is_given_up
}

#[tokio::test(start_paused = true)]
async fn a_move_for_which_nobody_asks_is_given_up() {
    let [less, more] = [
        STORE_MOVE_ABANDONED_SECONDS - 1,
        STORE_MOVE_ABANDONED_SECONDS + 1,
    ];
    assert!(!is_given_up_after(Duration::from_secs(less)).await);
    assert!(is_given_up_after(Duration::from_secs(more)).await);
    // Exactly then.
    let last = Instant::now();
    let followers = |open| Followers { open, last };
    assert_eq!(followers(0).give_up_at(), Some(last + ABANDONED));
    assert_eq!(followers(1).give_up_at(), None);
}

/// An unmount can store edits for minutes before the move gets its turn.
#[tokio::test(start_paused = true)]
async fn a_move_that_waits_for_its_turn_is_cancelled_at_once_and_never_works() {
    let work = begun();
    let turn = Arc::new(tokio::sync::Semaphore::new(0));
    let (moves, waits, carried) = (Arc::clone(&work), Arc::clone(&turn), Arc::clone(&work));
    let task = tokio::spawn(async move {
        let waiting = async {
            waits.acquire().await.unwrap().forget();
            moves.progress.begin_work()
        };
        carried.carry_out(waiting).await;
    });
    assert!(work.wait().await.is_none());
    work.progress.stop(Stop::Cancelled);
    let end = work.wait().await.expect("it waits for its turn");
    assert_eq!(state_of(&end), StoreMoveState::Cancelled);
    // The daemon still counts on the end of what waits.
    assert!(!task.is_finished());
    turn.add_permits(1);
    task.await.unwrap();
    assert!(!work.progress.is_working());
}

#[tokio::test]
async fn a_failure_is_the_answer() {
    let work = begun();
    work.carry_out(async { Err(busy()) }).await;
    let end = work.wait().await.unwrap();
    assert!(matches!(end, SpaceIpcResponse::Error { .. }), "{end:?}");
}

fn moves_with(last: Option<Arc<Move>>) -> Moves {
    let moves = Moves::new(Weak::new());
    *moves.last() = last;
    moves
}

#[tokio::test(start_paused = true)]
async fn an_end_that_nobody_has_asked_for_is_forgotten() {
    for (seconds, is_told) in [
        (STORE_MOVE_ABANDONED_SECONDS - 1, true),
        (STORE_MOVE_ABANDONED_SECONDS, false),
        (STORE_MOVE_ABANDONED_SECONDS + 1, false),
    ] {
        let work = begun();
        work.carry_out(async { Err(busy()) }).await;
        let moves = moves_with(Some(Arc::clone(&work)));
        moves.check_idle().unwrap();
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        let found = moves.find_or_begin(None, true).unwrap();
        assert_eq!(found.is_some(), is_told, "after {seconds} s");
        assert_eq!(moves.last().is_some(), is_told);
    }
    // Nor is it the end of a move to another place.
    let work = begun();
    work.carry_out(async { Ok(()) }).await;
    let moves = moves_with(Some(work));
    let other = Some(PathBuf::from("/other"));
    assert!(moves.find_or_begin(other, true).unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn an_ending_daemon_stops_a_move_and_says_if_it_goes_on() {
    assert!(moves_with(None).end().await);
    // One that notices, one whose disk does not answer, and one that waits for its turn.
    for (pause, is_working, may_go_on) in [
        (100, true, true),
        (60_000, true, false),
        (60_000, false, true),
    ] {
        let work = begun();
        if is_working {
            work.progress.begin_work().unwrap();
        }
        let stopped = Arc::clone(&work);
        let stubborn = async move {
            while stopped.progress.stopped_by().is_none() {
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            Err(busy())
        };
        let carried = Arc::clone(&work);
        let task = tokio::spawn(async move { carried.carry_out(stubborn).await });
        tokio::task::yield_now().await;
        let moves = moves_with(Some(Arc::clone(&work)));
        assert!(moves.check_idle().is_err());
        assert_eq!(moves.end().await, may_go_on);
        assert_eq!(work.progress.stopped_by(), Some(Stop::Ending));
        // Whatever comes later does nothing.
        assert!(work.progress.begin_work().is_err());
        assert!(matches!(
            moves.find_or_begin(Some("/other".into()), false),
            Err(SpaceError::Io(_))
        ));
        if pause == 100 {
            // The user has not cancelled it.
            let end = work.wait().await.unwrap();
            let told = matches!(&end, SpaceIpcResponse::Error { reason, .. }
                if reason.contains("repeat the command"));
            assert!(told, "{end:?}");
        }
        task.abort();
    }
    let moves = moves_with(None);
    assert!(moves.end().await);
    let said = moves.find_or_begin(None, false).err().unwrap().to_string();
    assert!(said.contains("kleya-spaced ends"), "{said}");
}
