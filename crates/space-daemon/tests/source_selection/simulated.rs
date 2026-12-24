//! Sources that answer after the time that a link would take.

use async_trait::async_trait;
use space_core::{model::Blake3Digest, Result};
use space_daemon::selection::{ChunkSource, Reply};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time::Instant;

/// How wide the times of a source spread: the standard deviation of their logarithm.
const SPREAD: f64 = 0.3;

/// A chunk whose number stands for its content. Only the link counts its size.
#[derive(Debug, Clone, Copy)]
pub struct Chunk {
    pub number: usize,
    pub size: usize,
}

impl Chunk {
    pub fn content(self) -> Vec<u8> {
        self.number.to_le_bytes().to_vec()
    }
}

/// The chunks that exist, by digest.
pub type Chunks = Arc<HashMap<Blake3Digest, Chunk>>;

/// The way to a source, and the time that the source itself takes.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    round_trip: Duration,
    service: Duration,
    megabits: u64,
    stalls_per_mille: u64,
    stall: Duration,
}

impl Link {
    /// Link with this bandwidth in Mbit/s, to a source with this median service time.
    pub const fn new(round_trip: Duration, service: Duration, megabits: u64) -> Self {
        assert!(megabits > 0);
        Self {
            round_trip,
            service,
            megabits,
            stalls_per_mille: 0,
            stall: Duration::ZERO,
        }
    }

    /// The same link, if some requests take longer by `stall`.
    pub const fn stalling(mut self, per_mille: u64, stall: Duration) -> Self {
        assert!(per_mille <= 1_000);
        self.stalls_per_mille = per_mille;
        self.stall = stall;
        self
    }
}

/// Source behind a [`Link`] that has every chunk.
pub struct Simulated {
    link: Link,
    chunks: Chunks,
    random: AtomicU64,
    /// When the link has sent everything that was asked for.
    free_at: Mutex<Instant>,
    pub asked: AtomicU64,
}

impl Simulated {
    /// Has to be called within a runtime.
    pub fn new(link: Link, chunks: Chunks, seed: u64) -> Self {
        Self {
            link,
            chunks,
            random: AtomicU64::new(seed),
            free_at: Mutex::new(Instant::now()),
            asked: AtomicU64::new(0),
        }
    }

    /// Next number of a `SplitMix64` sequence, between 0 and 1.
    fn random(&self) -> f64 {
        const STEP: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut x = self.random.fetch_add(STEP, Ordering::Relaxed);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((x ^ (x >> 31)) >> 11) as f64 / (1_u64 << 53) as f64
    }

    /// Service time of one request, from a logarithmic normal distribution.
    fn service(&self) -> Duration {
        let (a, b) = (self.random().max(f64::MIN_POSITIVE), self.random());
        let normal = (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos();
        self.link.service.mul_f64((SPREAD * normal).exp())
    }

    /// When `bytes` have left the link, if they come after everything that is being sent.
    fn send(&self, bytes: usize) -> Instant {
        let bits = bytes as u64 * 8;
        let mut free_at = self.free_at.lock().unwrap();
        let start = (*free_at).max(Instant::now());
        *free_at = start + Duration::from_nanos(bits * 1_000 / self.link.megabits);
        *free_at
    }
}

#[async_trait]
impl ChunkSource for Simulated {
    async fn ask(&self, digest: &Blake3Digest) -> Result<Reply> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        let is_stalled = self.random() * 1_000.0 < self.link.stalls_per_mille as f64;
        tokio::time::sleep(self.link.round_trip / 2 + self.service()).await;
        if is_stalled {
            tokio::time::sleep(self.link.stall).await;
        }
        let chunk = self.chunks[digest];
        let sent = self.send(chunk.size);
        tokio::time::sleep_until(sent + self.link.round_trip / 2).await;
        Ok(Reply::Chunk(chunk.content()))
    }
}
