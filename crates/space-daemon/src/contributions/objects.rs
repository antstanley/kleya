//! Checks loose Git objects of other hosts against their names.
//!
//! Git does not do this when it reads one, so a wrong one would replace a file in shared history.

use flate2::{Decompress, FlushDecompress, Status};
use sha1_checked::{CollisionResult, Digest as _, Sha1};
use space_core::{limits::FILE_BYTES_MAX, shared::Oid, Result, SpaceError};

/// Longest header, which is the type, a space, the size and a NUL byte.
const HEADER_BYTES_MAX: usize = 32;
const KINDS: [&str; 4] = ["blob", "tree", "commit", "tag"];
const BUFFER_BYTES: usize = 65_536;

/// Check of one object whose bytes come piece by piece. Its memory does not follow the size.
pub struct ObjectCheck {
    inflate: Decompress,
    hash: Sha1,
    /// The header, until it is complete.
    header: Vec<u8>,
    /// Size in the complete header.
    size: Option<u64>,
    /// Content bytes so far.
    len: u64,
    has_ended: bool,
    buffer: Vec<u8>,
}

fn damaged(reason: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("a contributed Git object is damaged: {reason}"),
    }
}

impl Default for ObjectCheck {
    fn default() -> Self {
        Self {
            inflate: Decompress::new(true),
            hash: Sha1::new(),
            header: Vec::new(),
            size: None,
            len: 0,
            has_ended: false,
            buffer: vec![0; BUFFER_BYTES],
        }
    }
}

impl ObjectCheck {
    /// Check `bytes`, which follow the ones before.
    pub fn update(&mut self, mut bytes: &[u8]) -> Result<()> {
        loop {
            if self.has_ended {
                return if bytes.is_empty() {
                    Ok(())
                } else {
                    Err(damaged("something follows its end"))
                };
            }
            let (read, written) = (self.inflate.total_in(), self.inflate.total_out());
            let buffer = &mut self.buffer;
            let status = self
                .inflate
                .decompress(bytes, buffer, FlushDecompress::None);
            let status = status.map_err(|err| damaged(&err.to_string()))?;
            let since = |total: u64, before: u64| usize::try_from(total - before);
            let read = since(self.inflate.total_in(), read).unwrap_or(usize::MAX);
            let written = since(self.inflate.total_out(), written).unwrap_or(usize::MAX);
            bytes = &bytes[read..];
            self.take(written)?;
            self.has_ended = status == Status::StreamEnd;
            // With room left in the buffer, nothing more can come from what was read.
            if !self.has_ended && bytes.is_empty() && written < self.buffer.len() {
                return Ok(());
            }
            if !self.has_ended && read == 0 && written == 0 {
                return Err(damaged("it cannot be decompressed"));
            }
        }
    }

    /// Take the first `len` bytes of the buffer.
    fn take(&mut self, len: usize) -> Result<()> {
        let inflated = &self.buffer[..len];
        self.hash.update(inflated);
        let Some(size) = self.size else {
            let end = inflated.iter().position(|byte| *byte == 0);
            let part = end.unwrap_or(len);
            if self.header.len() + part > HEADER_BYTES_MAX {
                return Err(damaged("its header is too long"));
            }
            self.header.extend_from_slice(&inflated[..part]);
            if let Some(end) = end {
                self.len = (len - end - 1) as u64;
                self.size = Some(parse_header(&self.header)?);
            }
            return self.check_len();
        };
        assert!(size <= FILE_BYTES_MAX);
        self.len += len as u64;
        self.check_len()
    }

    /// A small object can be the beginning of an endless one.
    fn check_len(&self) -> Result<()> {
        if self.size.is_some_and(|size| self.len > size) {
            return Err(damaged("it is longer than it says"));
        }
        Ok(())
    }

    /// End the check of an object with the name `oid`, all of whose bytes were given.
    pub fn finish(self, oid: &Oid) -> Result<()> {
        if !self.has_ended || self.size != Some(self.len) {
            return Err(damaged("it is not complete"));
        }
        let actual = name_in(self.hash)?;
        if actual != *oid {
            return Err(SpaceError::IntegrityMismatch {
                expected: oid.to_string(),
                actual: actual.to_string(),
            });
        }
        Ok(())
    }
}

/// The name of what was hashed, unless it was made to share that with something else. Git refuses
/// such an object as well when it receives one.
fn name_in(hash: Sha1) -> Result<Oid> {
    match hash.try_finalize() {
        CollisionResult::Ok(name) => Oid::from_bytes(name.into()),
        _ => Err(damaged("it was made to share its name with another")),
    }
}

/// Size of the content that follows a header.
fn parse_header(header: &[u8]) -> Result<u64> {
    let unknown = || damaged("its header is unknown");
    let header = std::str::from_utf8(header).map_err(|_| unknown())?;
    let (kind, size) = header.split_once(' ').ok_or_else(unknown)?;
    let is_number = !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit());
    if !KINDS.contains(&kind) || !is_number {
        return Err(unknown());
    }
    let size: u64 = size.parse().map_err(|_| unknown())?;
    if size > FILE_BYTES_MAX {
        return Err(damaged("it is too large"));
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write as _;

    fn deflate(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn name_of(object: &[u8]) -> Oid {
        Oid::from_bytes(Sha1::digest(object).into()).unwrap()
    }

    fn check(stored: &[u8], step: usize, oid: &Oid) -> Result<()> {
        let mut check = ObjectCheck::default();
        for part in stored.chunks(step) {
            check.update(part)?;
        }
        check.finish(oid)
    }

    fn object(kind: &str, content: &[u8]) -> Vec<u8> {
        let mut object = format!("{kind} {}\0", content.len()).into_bytes();
        object.extend_from_slice(content);
        object
    }

    #[test]
    fn an_object_is_accepted_in_any_pieces_by_its_name_only() {
        // `printf hello | git hash-object --stdin`
        let hello = Oid::new("b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0").unwrap();
        assert_eq!(name_of(&object("blob", b"hello")), hello);
        for content in [0, 1, BUFFER_BYTES - 1, BUFFER_BYTES, BUFFER_BYTES + 1] {
            let content: Vec<u8> = (0..content)
                .map(|at| u8::try_from(at % 251).unwrap())
                .collect();
            let object = object("blob", &content);
            let (stored, oid) = (deflate(&object), name_of(&object));
            for step in [1, 7, stored.len()] {
                check(&stored, step, &oid).unwrap();
            }
            let err = check(&stored, stored.len(), &hello).unwrap_err();
            assert!(matches!(err, SpaceError::IntegrityMismatch { .. }));
        }
    }

    #[test]
    fn a_damaged_object_is_refused_whatever_its_name() {
        let good = object("commit", b"tree x");
        let stored = deflate(&good);
        let mut longer = stored.clone();
        longer.push(0);
        let cases = [
            stored[..stored.len() - 1].to_vec(),
            longer,
            b"not compressed".to_vec(),
            Vec::new(),
            deflate(b""),
            deflate(b"commit 6"),
            deflate(b"commit 7\0tree x"),
            deflate(b"commit 5\0tree x"),
            deflate(b"commit +6\0tree x"),
            deflate(b"commit \0"),
            deflate(b"hook 6\0tree x"),
            deflate(b"commit6\0tree x"),
            deflate(&[b'1'; HEADER_BYTES_MAX + 1]),
            deflate(b"blob 99999999999999999999999\0"),
            deflate(format!("blob {}\0", FILE_BYTES_MAX + 1).as_bytes()),
        ];
        check(&stored, 3, &name_of(&good)).unwrap();
        for (number, case) in cases.iter().enumerate() {
            for step in [1, case.len().max(1)] {
                assert!(check(case, step, &name_of(&good)).is_err(), "{number}");
            }
        }
    }

    /// The beginning of the first of the two files from <https://shattered.io>, in which they
    /// differ. All that begins with it has a twin.
    const SHATTERED: [&str; 8] = [
        "255044462d312e330a25e2e3cfd30a0a0a312030206f626a0a3c3c2f57696474682032203020522f",
        "4865696768742033203020522f547970652034203020522f537562747970652035203020522f4669",
        "6c7465722036203020522f436f6c6f7253706163652037203020522f4c656e677468203820302052",
        "2f42697473506572436f6d706f6e656e7420383e3e0a73747265616d0affd8fffe00245348412d31",
        "20697320646561642121212121852fec092339759c39b1a1c63c4c97e1fffe017346dc9166b67e11",
        "8f029ab621b2560ff9ca67cca8c7f85ba84c79030c2b3de218f86db3a90901d5df45c14f26fedfb3",
        "dc38e96ac22fe7bd728f0e45bce046d23c570feb141398bb552ef5a0a82be331fea48037b8b5d71f",
        "0e332edf93ac3500eb4ddc0decc1a864790c782c76215660dd309791d06bd0af3f98cda4bc4629b1",
    ];

    #[test]
    fn what_was_made_to_have_a_twin_has_no_name() {
        let begin = hex::decode(SHATTERED.concat()).unwrap();
        for (len, is_safe) in [(192, true), (begin.len(), false)] {
            let mut hash = Sha1::new();
            hash.update(&begin[..len]);
            assert_eq!(name_in(hash).is_ok(), is_safe, "{len}");
        }
    }

    #[test]
    fn an_endless_object_is_refused_before_it_is_read() {
        let mut check = ObjectCheck::default();
        let stored = deflate(&[&b"blob 10\0"[..], &vec![0; 64 * BUFFER_BYTES]].concat());
        assert!(check.update(&stored).is_err());
        assert!(check.len <= 2 * BUFFER_BYTES as u64);
    }
}
