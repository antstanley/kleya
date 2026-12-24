//! Requests that bring several chunks: a range of a packlet, or a list for a peer.
//!
//! Each begins with the chunk that it is made for, so that nobody waits for the others. These are
//! handed over one by one as they arrive. Whatever goes wrong with one of them leaves it to its
//! own flight, which asks every source by the usual rules.

use crate::{
    hydrate::{ChunkLocation, ChunkSize, PackletIndex},
    mesh::PeerClient,
    selection::{Passenger, Reply, Request, Rest},
    sources::S3Access,
};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{PACKED_READ_BYTES_MAX, PACKED_READ_CHUNKS_MAX, PACKED_READ_CONTENT_BYTES_MAX},
    model::Blake3Digest,
    ports::RangeParts,
    progress::Progress,
    Result,
};
use std::sync::Arc;
use tracing::debug;

/// What S3 says about a chunk.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// Verified chunk bytes.
    Chunk(Vec<u8>),
    /// This packlet held the chunk and no longer exists.
    PackletGone(Blake3Digest),
}

/// A range of a packlet while it arrives.
struct PackletRange {
    parts: Box<dyn RangeParts>,
    keys: Arc<SpaceDomainKeys>,
    progress: Arc<Progress>,
    /// Bytes that have arrived and are not used yet.
    received: Vec<u8>,
    /// Where the first of them is in the packlet.
    offset: u64,
}

impl PackletRange {
    /// Wait for the frame of `at`, which lies behind those that were read before, and return the
    /// bytes of it. They are too few if the reply ends early.
    async fn frame(&mut self, at: &ChunkLocation) -> Result<Vec<u8>> {
        let range = at.range()?;
        assert!(range.start >= self.offset);
        loop {
            let gap = usize::try_from(range.start - self.offset).unwrap_or(usize::MAX);
            let gap = gap.min(self.received.len());
            self.received.drain(..gap);
            self.offset += gap as u64;
            let len = usize::try_from(range.end - range.start).unwrap_or(usize::MAX);
            if self.offset == range.start && self.received.len() >= len {
                let behind = self.received.split_off(len);
                self.offset = range.end;
                return Ok(std::mem::replace(&mut self.received, behind));
            }
            let Some(part) = self.parts.next().await? else {
                return Ok(std::mem::take(&mut self.received));
            };
            self.progress.advanced();
            self.received.extend_from_slice(&part);
        }
    }

    /// Hand over the other chunks. One that is damaged does not keep the next ones back.
    async fn rest(mut self, others: Vec<(Passenger, ChunkLocation)>) -> Result<()> {
        let mut left = others.into_iter();
        while left.as_slice().iter().any(|(chunk, _)| chunk.is_wanted()) {
            let Some((chunk, at)) = left.next() else {
                break;
            };
            let frame = self.frame(&at).await?;
            match at.decode(&self.keys, &frame) {
                Ok(bytes) => chunk.arrived(bytes),
                Err(err) => {
                    let chunk = chunk.digest().to_hex();
                    debug!(%chunk, error = %err, "a chunk beside another one cannot be used");
                }
            }
        }
        Ok(())
    }
}

/// Read the chunk at `at`, and others that lie behind it, with one range request.
pub(crate) async fn from_store(
    access: &S3Access,
    index: &PackletIndex,
    at: &ChunkLocation,
    request: &Request,
) -> Result<Found> {
    let range = at.range()?;
    let behind = index.behind(at, &request.waiting());
    let taken = behind.into_iter();
    let others: Vec<_> = taken
        .filter_map(|at| Some((request.take(&at.entry.chunk)?, at)))
        .collect();
    let last = others
        .last()
        .map_or(Ok(range.clone()), |(_, at)| at.range())?;
    assert!(last.end >= range.end);
    let key = s3_keys::packlet(&at.packlet);
    let parts = access
        .store
        .get_range_parts(&key, range.start, last.end - 1);
    let Some(parts) = parts.await? else {
        return Ok(Found::PackletGone(at.packlet));
    };
    request.progress().advanced();
    let mut packlet = PackletRange {
        parts,
        keys: Arc::clone(&access.keys),
        progress: Arc::clone(request.progress()),
        received: Vec::new(),
        offset: range.start,
    };
    let frame = packlet.frame(at).await?;
    if !others.is_empty() {
        request.go_on(Box::pin(packlet.rest(others)));
    }
    at.decode(&access.keys, &frame).map(Found::Chunk)
}

/// Ask `peer` for `digest`, and for others that are wanted. How large they are is known from
/// `index`.
pub(crate) async fn from_peer(
    peer: &PeerClient,
    index: &PackletIndex,
    digest: &Blake3Digest,
    request: &Request,
) -> Result<Reply> {
    let mut others = beside(index, digest, request);
    let mut digests = vec![*digest];
    digests.extend(others.iter().map(|chunk| *chunk.digest()));
    let progress = Arc::clone(request.progress());
    let mut replies = peer.request_chunks(&digests, progress).await?;
    loop {
        let (got, bytes) = replies.next().await?.ok_or_else(|| {
            crate::selection::failure("a peer left out the chunk that it was asked for first")
        })?;
        if got != *digest {
            hand_over(&mut others, &got, bytes);
            continue;
        }
        if !others.is_empty() {
            let rest: Rest = Box::pin(async move {
                while others.iter().any(Passenger::is_wanted) {
                    let Some((got, bytes)) = replies.next().await? else {
                        break;
                    };
                    hand_over(&mut others, &got, bytes);
                }
                Ok(())
            });
            request.go_on(rest);
        }
        return Ok(bytes.map_or(Reply::Missing, Reply::Chunk));
    }
}

/// The chunks to ask a peer for beside `digest`: those that have waited longest, as many as one
/// request may bring.
fn beside(index: &PackletIndex, digest: &Blake3Digest, request: &Request) -> Vec<Passenger> {
    let Some(own) = index.size(digest) else {
        return Vec::new();
    };
    let mut load = Load::new(&own);
    let mut others = Vec::new();
    for other in request.waiting() {
        let Some(size) = index.size(&other) else {
            continue;
        };
        let Some(more) = load.with(&size) else {
            break;
        };
        if let Some(chunk) = request.take(&other) {
            load = more;
            others.push(chunk);
        }
    }
    assert_eq!(others.len(), load.others);
    assert!(others.len() <= PACKED_READ_CHUNKS_MAX);
    others
}

/// What one request to a peer brings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Load {
    sent: usize,
    /// Content of the other chunks.
    content: usize,
    others: usize,
}

impl Load {
    /// Only the chunk that the request is made for, however large that is.
    const fn new(own: &ChunkSize) -> Self {
        Self {
            sent: own.sent,
            content: 0,
            others: 0,
        }
    }

    /// With one more chunk, or `None` if one request may not bring that much.
    fn with(self, size: &ChunkSize) -> Option<Self> {
        let more = Self {
            sent: self.sent.checked_add(size.sent)?,
            content: self.content.checked_add(size.content)?,
            others: self.others + 1,
        };
        let has_room = more.sent <= PACKED_READ_BYTES_MAX
            && more.content <= PACKED_READ_CONTENT_BYTES_MAX
            && more.others <= PACKED_READ_CHUNKS_MAX;
        has_room.then_some(more)
    }
}

/// Hand `bytes` over to the flight of `digest`, or tell it that the peer does not have them.
fn hand_over(others: &mut Vec<Passenger>, digest: &Blake3Digest, bytes: Option<Vec<u8>>) {
    let Some(at) = others.iter().position(|chunk| chunk.digest() == digest) else {
        return;
    };
    let chunk = others.swap_remove(at);
    if let Some(bytes) = bytes {
        chunk.arrived(bytes);
    }
}

#[cfg(test)]
mod tests;
