//! The rule by which the worker judges the format of a Space, with the copy of a daemon here.

use super::*;
use space_core::{
    crypto::{sign_space_format, HybridSigningKeyPair},
    fakes::{FakeClock, InMemoryObjectStore},
    ports::PutCondition,
};
use std::sync::Arc;

const NEWER: u32 = SPACE_FORMAT + 1;

struct Bench {
    root: HybridSigningKeyPair,
    store: InMemoryObjectStore,
}

impl Bench {
    fn new() -> Self {
        Self {
            root: HybridSigningKeyPair::generate().unwrap(),
            store: InMemoryObjectStore::new(Arc::new(FakeClock::new(1_800_000_000))),
        }
    }

    fn record(&self, format: u32) -> SpaceFormat {
        sign_space_format(&self.root, format).unwrap()
    }

    /// The rule on a machine whose daemon has seen the format `saved`.
    fn rule(&self, saved: Option<u32>) -> FormatRule {
        let (id, root) = (self.root.space_id(), self.root.public_key().clone());
        let saved = saved.map(|format| VerifiedFormat::verify(self.record(format), &id, &root));
        FormatRule {
            space: SpaceName::new("work").unwrap(),
            space_id: id,
            root_public_key: root,
            saved: saved.map(Result::unwrap),
        }
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) {
        let any = PutCondition::Unconditional;
        self.store.put(key, bytes, any).await.unwrap();
    }

    async fn put_format(&self, format: u32) {
        let bytes = serde_json::to_vec(&self.record(format)).unwrap();
        self.put(s3_keys::format_record(), bytes).await;
    }

    async fn raise(&self, saved: Option<u32>, wanted: Option<u32>) -> u32 {
        let record = wanted.map(|format| self.record(format));
        match self.rule(saved).raise(&self.store, record).await.unwrap() {
            WorkerResponse::FormatState { format } => format,
            other => panic!("unexpected answer {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_kleya_is_outdated_above_its_own_format_only() {
    let bench = Bench::new();
    for (saved, stored, is_known) in [
        (None, None, true),
        (None, Some(SPACE_FORMAT), true),
        (None, Some(NEWER), false),
        // The bucket has lost it, or has an older one.
        (Some(NEWER), None, false),
        (Some(NEWER), Some(SPACE_FORMAT), false),
        (Some(SPACE_FORMAT), Some(NEWER), false),
    ] {
        match stored {
            Some(format) => bench.put_format(format).await,
            None => bench.store.delete(s3_keys::format_record()).await.unwrap(),
        }
        let checked = bench.rule(saved).check(&bench.store).await;
        assert_eq!(checked.is_ok(), is_known, "{saved:?} {stored:?}");
        if let Err(refused) = checked {
            let expected = format!("(format {NEWER}, this kleya has {SPACE_FORMAT})");
            assert!(refused.to_string().contains(&expected), "{refused}");
        }
    }
}

#[tokio::test]
async fn what_a_daemon_here_has_seen_is_put_back() {
    let bench = Bench::new();
    bench.put(s3_keys::manifest(), b"manifest".into()).await;
    for damaged in [None, Some(&b"{"[..])] {
        if let Some(bytes) = damaged {
            bench.put(s3_keys::format_record(), bytes.into()).await;
        }
        // A look changes nothing.
        assert_eq!(bench.raise(Some(5), None).await, 5);
        let seen = bench.rule(None).read(&bench.store).await.unwrap();
        assert_eq!(number_of(seen.record.as_ref()), 1);
        assert_eq!(bench.raise(Some(5), Some(2)).await, 5);
        assert_eq!(bench.raise(None, None).await, 5);
        bench.store.delete(s3_keys::format_record()).await.unwrap();
    }
}

/// The settings may name a wrong place, and nothing may look like a Space there afterwards.
#[tokio::test]
async fn an_empty_prefix_stays_empty() {
    let bench = Bench::new();
    assert_eq!(bench.raise(None, Some(2)).await, 1);
    // Something of somebody else is no part of a Space.
    bench.put("photos/1.jpg", b"x".into()).await;
    assert_eq!(bench.raise(None, Some(2)).await, 1);
    let kept = bench.store.list("").await.unwrap();
    assert_eq!(kept.len(), 1);
    bench.put(s3_keys::manifest(), b"manifest".into()).await;
    assert_eq!(bench.raise(None, Some(2)).await, 2);
}
