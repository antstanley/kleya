//! Sources that answer after the time that a link would take.

use async_trait::async_trait;
use space_core::{model::Blake3Digest, progress::Progress, Result};
use space_daemon::selection::{ChunkSource, Reply, Request};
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
    kilobits: u64,
    stalls_per_mille: u64,
    stall: Duration,
    is_shared: bool,
}

impl Link {
    /// Link with this bandwidth in Mbit/s, to a source with this median service time.
    pub const fn new(round_trip: Duration, service: Duration, megabits: u64) -> Self {
        assert!(megabits > 0);
        Self {
            round_trip,
            service,
            kilobits: megabits * 1_000,
            stalls_per_mille: 0,
            stall: Duration::ZERO,
            is_shared: false,
        }
    }

    /// Link with this bandwidth in kbit/s, of which everything that is being sent gets an equal
    /// share. That is what matters if it is slow. Otherwise chunks are sent one after another.
    pub const fn slow(round_trip: Duration, kilobits: u64) -> Self {
        let mut link = Self::new(round_trip, Duration::ZERO, 1);
        link.kilobits = kilobits;
        link.is_shared = true;
        link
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
    /// Chunks that are being sent.
    sending: AtomicU64,
    pub asked: AtomicU64,
}

/// Counts a chunk for as long as it is being sent.
struct Sending<'a>(&'a AtomicU64);

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Simulated {
    /// Has to be called within a runtime.
    pub fn new(link: Link, chunks: Chunks, seed: u64) -> Self {
        Self {
            link,
            chunks,
            random: AtomicU64::new(seed),
            free_at: Mutex::new(Instant::now()),
            sending: AtomicU64::new(0),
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

    /// Wait until `bytes` have left the link.
    async fn send(&self, bytes: usize, progress: &Progress) {
        const TICK: Duration = Duration::from_millis(10);
        let bits = bytes as u64 * 8;
        if !self.link.is_shared {
            let sent = {
                let mut free_at = self.free_at.lock().unwrap();
                let start = (*free_at).max(Instant::now());
                *free_at = start + Duration::from_nanos(bits * 1_000_000 / self.link.kilobits);
                *free_at
            };
            return tokio::time::sleep_until(sent).await;
        }
        self.sending.fetch_add(1, Ordering::Relaxed);
        let _sending = Sending(&self.sending);
        let mut left = bits as f64;
        while left > 0.0 {
            tokio::time::sleep(TICK).await;
            progress.advanced();
            let shares = self.sending.load(Ordering::Relaxed) as f64;
            left -= self.link.kilobits as f64 * 1_000.0 * TICK.as_secs_f64() / shares;
        }
    }
}

#[async_trait]
impl ChunkSource for Simulated {
    async fn ask(&self, digest: &Blake3Digest, request: &Request) -> Result<Reply> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        let is_stalled = self.random() * 1_000.0 < self.link.stalls_per_mille as f64;
        tokio::time::sleep(self.link.round_trip / 2 + self.service()).await;
        if is_stalled {
            tokio::time::sleep(self.link.stall).await;
        }
        let chunk = self.chunks[digest];
        self.send(chunk.size, request.progress()).await;
        tokio::time::sleep(self.link.round_trip / 2).await;
        Ok(Reply::Chunk(chunk.content()))
    }
}
