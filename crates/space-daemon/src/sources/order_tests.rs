//! The order in which sources are asked, with peers that hang.

use super::*;
use crate::packlets::lock;
use space_core::model::KeyId;
use std::time::Duration;
use tokio::time::sleep;

const MILLI: Duration = Duration::from_millis(1);
const CHUNK: &[u8] = b"chunk";

#[derive(Debug, Clone, Copy)]
enum Answer {
    Has,
    Misses,
    /// Until the attempt times out.
    Hangs,
    /// The chunk is there, and cannot be used.
    Damaged,
    /// A packlet, which may hold the chunk, has a key that this host lacks.
    NoKey,
}

/// Source 0 is S3, and the others are peers. If S3 has the chunk, it is known where.
struct Scripted<'a> {
    number: u8,
    answer: Answer,
    asked: &'a Mutex<Vec<u8>>,
}

impl Ask for Scripted<'_> {
    fn peer(&self) -> Option<IrohEndpointId> {
        (self.number != 0).then(|| IrohEndpointId::from_bytes([self.number; 32]))
    }

    fn has_located(&self, _: &Blake3Digest) -> bool {
        self.number == 0 && matches!(self.answer, Answer::Has)
    }

    async fn attempt(&self, _: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        lock(self.asked).push(self.number);
        match self.answer {
            Answer::Has => Ok(Some(CHUNK.to_vec())),
            Answer::Misses => Ok(None),
            Answer::Hangs => in_time("a test", std::future::pending()).await,
            Answer::Damaged => Err(SpaceError::Crypto {
                reason: "damaged".into(),
            }),
            Answer::NoKey => Err(SpaceError::UnknownKeyId {
                key_id: KeyId::FIRST,
            }),
        }
    }
}

/// Ask `sources` in the given order. Returns the result, who was asked and how long it took.
async fn ask(
    failures: &Failures,
    sources: &[(u8, Answer)],
) -> (Result<Option<Vec<u8>>>, Vec<u8>, Duration) {
    let asked = Mutex::default();
    let scripted = sources.iter().map(|&(number, answer)| Scripted {
        number,
        answer,
        asked: &asked,
    });
    let started = Instant::now();
    let digest = Blake3Digest::hash(CHUNK);
    let result = ask_in_turn(scripted.collect(), failures, &digest).await;
    let asked = std::mem::take(&mut *lock(&asked));
    (result, asked, started.elapsed())
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_hangs_costs_one_attempt_and_is_then_asked_last() {
    let failures = Failures::default();
    let sources = [(1, Answer::Hangs), (2, Answer::Misses), (0, Answer::Has)];
    let (result, asked, took) = ask(&failures, &sources).await;
    assert!(result.unwrap().is_some());
    assert_eq!((asked, took), (vec![1, 0], ATTEMPT_TIMEOUT));

    let (result, asked, took) = ask(&failures, &sources).await;
    assert!(result.unwrap().is_some());
    assert_eq!((asked, took), (vec![2, 0], Duration::ZERO));

    // The time runs from the failure.
    sleep(PEER_LAST_AFTER_FAILURE.checked_sub(MILLI).unwrap()).await;
    assert_eq!(ask(&failures, &sources).await.1, [2, 0]);
    sleep(MILLI).await;
    assert_eq!(ask(&failures, &sources).await.1, [1, 0]);
}

/// As when a relay or a tunnel between the hosts fails, and the bucket can be reached.
#[tokio::test(start_paused = true)]
async fn peers_that_hang_together_leave_time_for_s3() {
    let failures = Failures::default();
    let mut sources: Vec<_> = (1..=64).map(|peer| (peer, Answer::Hangs)).collect();
    sources.push((0, Answer::Has));
    let (result, asked, took) = ask(&failures, &sources).await;
    assert_eq!(result.unwrap().unwrap(), CHUNK);
    assert_eq!((asked, took), (vec![1, 0], ATTEMPT_TIMEOUT));

    // While nobody knows where S3 has the chunk, another peer may be faster. One has it here.
    let answers = [Answer::Hangs, Answer::Has];
    let sources = [(1, answers[0]), (2, answers[1]), (0, Answer::Misses)];
    let (result, asked, _) = ask(&Failures::default(), &sources).await;
    assert!(result.unwrap().is_some());
    assert_eq!(asked, [1, 2]);
}

#[tokio::test]
async fn without_store_access_a_chunk_does_not_count_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mesh = Mesh::new(
        crate::bus::KleyadSockets::in_run_dir(dir.path()),
        space_core::model::SpaceName::new("alpha").unwrap(),
        dir.path().join("alpha.sock"),
        Arc::new(crate::content::ContentStore::new()),
        Arc::new(space_core::ports::SystemClock),
    );
    let hydrator = MeshHydrator::new(mesh.unwrap(), Arc::new(PackletIndex::new()));
    let digest = Blake3Digest::hash(CHUNK);
    let intent = FetchIntent::foreground();
    let err = hydrator.fetch_chunk(&digest, &intent).await.unwrap_err();
    assert!(!is_unusable(&err), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_has_failed_is_still_asked_and_counts_again_once_it_answers() {
    let failures = Failures::default();
    let hanging = [(1, Answer::Hangs), (0, Answer::Misses)];
    let (result, asked, _) = ask(&failures, &hanging).await;
    // It may have the chunk, so this is no miss.
    assert!(result.is_err());
    assert_eq!(asked, [1, 0]);

    let only_there = [(1, Answer::Has), (0, Answer::Misses)];
    let (result, asked, _) = ask(&failures, &only_there).await;
    assert_eq!(result.unwrap().unwrap(), CHUNK);
    assert_eq!(asked, [0, 1]);
    let (result, asked, _) = ask(&failures, &only_there).await;
    assert!(result.unwrap().is_some());
    assert_eq!(asked, [1]);

    let nowhere = [(1, Answer::Misses), (0, Answer::Misses)];
    let (result, asked, _) = ask(&failures, &nowhere).await;
    assert_eq!(result.unwrap(), None);
    assert_eq!(asked, [1, 0]);
}

/// A flush gives up content that is damaged. It must not if the chunk may be elsewhere.
#[tokio::test(start_paused = true)]
async fn damage_is_reported_only_if_nothing_else_is_open() {
    let (damaged, no_key, hangs) = (Answer::Damaged, Answer::NoKey, Answer::Hangs);
    for (answers, expected) in [
        ([damaged, damaged], "damaged"),
        ([damaged, Answer::Misses], "damaged"),
        ([damaged, no_key], "no key is known"),
        ([no_key, damaged], "no key is known"),
        ([damaged, hangs], "took too long"),
        ([hangs, damaged], "took too long"),
    ] {
        let sources = [(1, answers[0]), (0, answers[1])];
        let (result, asked, _) = ask(&Failures::default(), &sources).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains(expected), "{answers:?}: {err}");
        assert_eq!(is_unusable(&err), expected == "damaged");
        assert_eq!(asked, [1, 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_flight_passes_over_a_peer_that_failed_another_one_meanwhile() {
    let failures = Failures::default();
    let first = [(2, Answer::Hangs), (0, Answer::Has)];
    let second = [(1, Answer::Hangs), (2, Answer::Hangs), (0, Answer::Has)];
    let (first, second) = tokio::join!(ask(&failures, &first), async {
        sleep(MILLI).await;
        ask(&failures, &second).await
    });
    assert_eq!(first.1, [2, 0]);
    assert_eq!(second.1, [1, 0]);
    assert_eq!(second.2, ATTEMPT_TIMEOUT);

    // Also if it is not known where S3 has the chunk.
    let failures = Failures::default();
    let first = [(2, Answer::Hangs), (0, Answer::Misses)];
    let second = [(1, Answer::Hangs), (2, Answer::Hangs), (0, Answer::Misses)];
    let (_, second) = tokio::join!(ask(&failures, &first), async {
        sleep(MILLI).await;
        ask(&failures, &second).await
    });
    assert_eq!(second.1, [1, 0, 2]);
}
