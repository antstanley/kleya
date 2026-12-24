//! Gear-table `FastCDC` content-defined chunker (`16 KiB` min / `64 KiB` avg / `256 KiB` max).

use crate::{
    limits::{CHUNK_AVG_BYTES, CHUNK_MAX_BYTES, CHUNK_MIN_BYTES},
    model::{Blake3Digest, ChunkRef},
};
use std::sync::OnceLock;

/// Bits of [`MASK_S`] and [`MASK_L`]. No cut happens in the first `CHUNK_MIN_BYTES`, so these are
/// not simply one more and one less than the 16 bits of 64 KiB: they were chosen by measurement.
/// Random data gives 66 KiB on average, and source files and binaries 63 to 66 KiB.
const MASK_S_BITS: u32 = 18;
const MASK_L_BITS: u32 = 13;
/// Normalized `FastCDC` mask for bytes `[MIN, AVG)`, where a cut is unlikely.
const MASK_S: u64 = 0xaaaa_aaaa_a000_0000;
/// Normalized `FastCDC` mask for bytes `[AVG, MAX)`, where a cut is likely.
const MASK_L: u64 = 0xaaaa_aa80_0000_0000;

const _: () = assert!(MASK_S.count_ones() == MASK_S_BITS);
const _: () = assert!(MASK_L.count_ones() == MASK_L_BITS);
const _: () = assert!(MASK_L_BITS < MASK_S_BITS);
// Where the strict mask cuts, the other one does too, so chunks fall back into step after an edit.
const _: () = assert!(MASK_S & MASK_L == MASK_L);
// Bit `n` depends on the last `n + 1` bytes: a cut depends on at least 30 of them.
const _: () = assert!(MASK_S.trailing_zeros() >= 29);

/// One borrowed slice produced by [`chunk_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSlice<'a> {
    /// Byte offset from the start of the input buffer.
    pub offset: u64,
    /// Borrowed chunk bytes (`1..=CHUNK_MAX_BYTES`).
    pub data: &'a [u8],
}

fn gear_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut xof = blake3::Hasher::new_derive_key("kleya-space 2026-12 v1 fastcdc-gear-table")
            .finalize_xof();
        let mut raw = [0u8; 256 * 8];
        xof.fill(&mut raw);
        let mut table = [0u64; 256];
        for (idx, slot) in table.iter_mut().enumerate() {
            let base = idx * 8;
            *slot = u64::from_le_bytes([
                raw[base],
                raw[base + 1],
                raw[base + 2],
                raw[base + 3],
                raw[base + 4],
                raw[base + 5],
                raw[base + 6],
                raw[base + 7],
            ]);
        }
        table
    })
}

/// Find the next `FastCDC` cut length inside `remaining` using the deterministic Gear table.
#[must_use]
pub fn next_cut(remaining: &[u8]) -> usize {
    let n = remaining.len();
    if n <= CHUNK_MIN_BYTES {
        return n;
    }
    let table = gear_table();
    let max_pos = n.min(CHUNK_MAX_BYTES);
    let normal_pos = n.min(CHUNK_AVG_BYTES);
    let mut fp: u64 = 0;

    let mut i = CHUNK_MIN_BYTES;
    while i < normal_pos {
        fp = (fp << 1).wrapping_add(table[usize::from(remaining[i])]);
        if (fp & MASK_S) == 0 {
            return i + 1;
        }
        i += 1;
    }
    while i < max_pos {
        fp = (fp << 1).wrapping_add(table[usize::from(remaining[i])]);
        if (fp & MASK_L) == 0 {
            return i + 1;
        }
        i += 1;
    }
    max_pos
}

/// Split `data` into content-defined `FastCDC` chunks respecting `16 / 64 / 256 KiB` bounds.
#[must_use]
pub fn chunk_bytes(data: &[u8]) -> Vec<ChunkSlice<'_>> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::with_capacity(data.len().div_ceil(CHUNK_AVG_BYTES));
    let mut offset: usize = 0;
    while offset < data.len() {
        let len = next_cut(&data[offset..]);
        assert!((1..=CHUNK_MAX_BYTES).contains(&len));
        chunks.push(ChunkSlice {
            offset: offset as u64,
            data: &data[offset..offset + len],
        });
        offset += len;
    }
    assert_eq!(offset, data.len());
    chunks
}

/// Split `data` into content-defined `FastCDC` chunks and hash each chunk with `BLAKE3`.
#[must_use]
pub fn chunk_into_refs(data: &[u8]) -> Vec<(ChunkRef, &[u8])> {
    let slices = chunk_bytes(data);
    let mut out = Vec::with_capacity(slices.len());
    for slice in slices {
        let len = u32::try_from(slice.data.len()).unwrap_or(u32::MAX);
        assert!((len as usize) <= CHUNK_MAX_BYTES);
        let chunk_ref = ChunkRef {
            offset: slice.offset,
            len,
            blake3: Blake3Digest::hash(slice.data),
        };
        out.push((chunk_ref, slice.data));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes that look random and are the same every time.
    fn random(seed: &str, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        let mut hasher = blake3::Hasher::new_derive_key("chunker-average-test");
        hasher.update(seed.as_bytes());
        hasher.finalize_xof().fill(&mut bytes);
        bytes
    }

    #[test]
    fn the_average_chunk_is_close_to_the_target() {
        const BYTES: usize = 16 * 1_024 * 1_024;
        let tolerance = CHUNK_AVG_BYTES / 10;
        for seed in ["one", "two", "three", "four"] {
            let data = random(seed, BYTES);
            let chunks = chunk_bytes(&data);
            let average = BYTES / chunks.len();
            assert!(
                average.abs_diff(CHUNK_AVG_BYTES) <= tolerance,
                "{seed}: {average}"
            );
            let (_last, others) = chunks.split_last().unwrap();
            let lengths = others.iter().map(|chunk| chunk.data.len());
            assert!(lengths.clone().min().unwrap() > CHUNK_MIN_BYTES);
            assert!(lengths.max().unwrap() <= CHUNK_MAX_BYTES);
        }
    }

    #[test]
    fn content_without_a_cut_is_split_at_the_maximum() {
        let lengths = |len: usize| {
            let zeros = vec![0; len];
            let chunks = chunk_bytes(&zeros);
            chunks
                .iter()
                .map(|chunk| chunk.data.len())
                .collect::<Vec<_>>()
        };
        assert_eq!(lengths(0), [0; 0]);
        for len in [
            1,
            CHUNK_MIN_BYTES - 1,
            CHUNK_MIN_BYTES,
            CHUNK_MIN_BYTES + 1,
            CHUNK_MAX_BYTES - 1,
            CHUNK_MAX_BYTES,
        ] {
            assert_eq!(lengths(len), [len]);
        }
        assert_eq!(lengths(CHUNK_MAX_BYTES + 1), [CHUNK_MAX_BYTES, 1]);
    }

    #[test]
    fn a_cut_needs_more_than_the_minimum() {
        // Whatever follows, the first bytes stay together.
        for seed in 0..200 {
            let data = random(&seed.to_string(), CHUNK_MIN_BYTES + 1);
            assert_eq!(next_cut(&data[..CHUNK_MIN_BYTES - 1]), CHUNK_MIN_BYTES - 1);
            assert_eq!(next_cut(&data[..CHUNK_MIN_BYTES]), CHUNK_MIN_BYTES);
            assert_eq!(next_cut(&data), CHUNK_MIN_BYTES + 1);
        }
    }

    #[test]
    fn fastcdc_preserves_bytes_and_enforces_bounds() {
        let mut buf = vec![0u8; 600_000];
        let mut xof = blake3::Hasher::new_derive_key("fastcdc-test-data").finalize_xof();
        xof.fill(&mut buf);

        let chunks = chunk_into_refs(&buf);
        assert!(chunks.len() > 2);

        let mut reconstructed = Vec::with_capacity(buf.len());
        let mut expected_offset = 0u64;
        for (idx, (cref, slice)) in chunks.iter().enumerate() {
            assert_eq!(cref.offset, expected_offset);
            assert_eq!(cref.len as usize, slice.len());
            assert!(slice.len() <= CHUNK_MAX_BYTES);
            if idx + 1 < chunks.len() {
                assert!(slice.len() >= CHUNK_MIN_BYTES);
            }
            assert_eq!(cref.blake3, Blake3Digest::hash(slice));
            reconstructed.extend_from_slice(slice);
            expected_offset += u64::from(cref.len);
        }
        assert_eq!(reconstructed, buf);
    }

    #[test]
    fn fastcdc_resynchronizes_after_prefix_insertion() {
        let mut base = vec![0u8; 512_000];
        blake3::Hasher::new_derive_key("fastcdc-shift-test")
            .finalize_xof()
            .fill(&mut base);
        let mut shifted = Vec::with_capacity(base.len() + 137);
        shifted.extend_from_slice(&[0xAB; 137]);
        shifted.extend_from_slice(&base);

        let base_hashes: std::collections::BTreeSet<Blake3Digest> = chunk_into_refs(&base)
            .into_iter()
            .map(|(c, _)| c.blake3)
            .collect();
        let shifted_hashes: std::collections::BTreeSet<Blake3Digest> = chunk_into_refs(&shifted)
            .into_iter()
            .map(|(c, _)| c.blake3)
            .collect();
        let shared = base_hashes.intersection(&shifted_hashes).count();
        assert!(
            shared >= 2,
            "expected FastCDC to share chunks after insertion, shared={shared}"
        );
    }
}
