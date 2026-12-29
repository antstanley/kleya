//! Safe, bounded RFC 4506 XDR reader and writer (`unsafe_code = "forbid"`).

use space_core::{Result, SpaceError};

/// Hard ceiling on a single decoded XDR variable-length opaque or string payload (2 MiB).
pub const XDR_OPAQUE_MAX: usize = 2 * 1024 * 1024;

/// XDR binary encoder aligned to 4-byte boundaries.
#[derive(Debug, Default, Clone)]
pub struct XdrWriter {
    buf: Vec<u8>,
}

impl XdrWriter {
    /// Allocate an empty XDR writer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate a writer with an initial byte capacity.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    /// Consume the writer and return the encoded bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Current encoded length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Return `true` if no bytes have been written.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Append a big-endian `u32`.
    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    /// Append a big-endian `i32`.
    pub fn write_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    /// Append a big-endian `u64`.
    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    /// Append an XDR boolean (`0` or `1`).
    pub fn write_bool(&mut self, v: bool) {
        self.write_u32(u32::from(v));
    }

    /// Append fixed-length raw bytes padded to a 4-byte boundary.
    pub fn write_fixed_opaque(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        let pad = (4 - (bytes.len() % 4)) % 4;
        for _ in 0..pad {
            self.buf.push(0);
        }
    }

    /// Append variable-length opaque bytes prefixed with a 4-byte length and 4-byte aligned.
    pub fn write_opaque(&mut self, bytes: &[u8]) {
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        self.write_u32(len);
        self.write_fixed_opaque(bytes);
    }

    /// Append a UTF-8 string as variable-length XDR opaque data.
    pub fn write_string(&mut self, s: &str) {
        self.write_opaque(s.as_bytes());
    }
}

/// Bounds-checked XDR binary decoder aligned to 4-byte boundaries.
#[derive(Debug, Clone)]
pub struct XdrReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> XdrReader<'a> {
    /// Construct a reader over `buf`.
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Remaining unread byte count.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// Read a big-endian `u32`.
    pub fn read_u32(&mut self) -> Result<u32> {
        let slice = self.take_exact(4)?;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    /// Read a big-endian `i32`.
    pub fn read_i32(&mut self) -> Result<i32> {
        let slice = self.take_exact(4)?;
        Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    /// Read a big-endian `u64`.
    pub fn read_u64(&mut self) -> Result<u64> {
        let slice = self.take_exact(8)?;
        Ok(u64::from_be_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    /// Read an XDR boolean (`0` or `1`).
    pub fn read_bool(&mut self) -> Result<bool> {
        match self.read_u32()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SpaceError::Serialization {
                reason: format!("invalid XDR bool value {other}"),
            }),
        }
    }

    /// Read `len` fixed-size bytes and skip trailing 4-byte alignment padding.
    pub fn read_fixed_opaque(&mut self, len: usize) -> Result<&'a [u8]> {
        let data = self.take_exact(len)?;
        let pad = (4 - (len % 4)) % 4;
        let _ = self.take_exact(pad)?;
        Ok(data)
    }

    /// Read variable-length opaque bytes capped at `max_len` (and `XDR_OPAQUE_MAX`).
    pub fn read_opaque(&mut self, max_len: usize) -> Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        let bound = max_len.min(XDR_OPAQUE_MAX);
        if len > bound {
            return Err(SpaceError::PayloadTooLarge {
                kind: "XDR opaque",
                bytes: len,
                max: bound,
            });
        }
        Ok(self.read_fixed_opaque(len)?.to_vec())
    }

    /// Read a UTF-8 string capped at `max_len` bytes.
    pub fn read_string(&mut self, max_len: usize) -> Result<String> {
        let bytes = self.read_opaque(max_len)?;
        String::from_utf8(bytes).map_err(|_| SpaceError::Serialization {
            reason: "XDR string is not valid UTF-8".into(),
        })
    }

    fn take_exact(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| SpaceError::Serialization {
                reason: "XDR cursor overflow".into(),
            })?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| SpaceError::Serialization {
                reason: format!(
                    "truncated XDR input: need {n} bytes, have {}",
                    self.remaining()
                ),
            })?;
        self.pos = end;
        Ok(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xdr_roundtrip_and_padding() {
        let mut w = XdrWriter::new();
        w.write_u32(0x1234_5678);
        w.write_u64(0xdead_beef_cafe_babe);
        w.write_bool(true);
        w.write_string("abc");
        w.write_opaque(&[1, 2, 3, 4, 5]);

        let bytes = w.into_bytes();
        assert_eq!(bytes.len() % 4, 0);

        let mut r = XdrReader::new(&bytes);
        assert_eq!(r.read_u32().unwrap(), 0x1234_5678);
        assert_eq!(r.read_u64().unwrap(), 0xdead_beef_cafe_babe);
        assert!(r.read_bool().unwrap());
        assert_eq!(r.read_string(64).unwrap(), "abc");
        assert_eq!(r.read_opaque(64).unwrap(), vec![1, 2, 3, 4, 5]);
        assert_eq!(r.remaining(), 0);
    }
}
