//! Region stream codec: decode (every version the game reads: majors 0..=8,
//! minors ..=8, plus pre-versioned saves) and encode (7.8).

pub mod legacy;
pub mod nbt;
mod reader;
mod writer;
mod zipio;

pub use reader::decode_region;
pub use writer::encode_region;
pub use zipio::{read_region_container, write_region_container};

use crate::model::DecodedRegion;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatVersion {
    pub major: u16,
    pub minor: u16,
}

impl FormatVersion {
    pub fn packed(self) -> i32 {
        ((self.major as i32) << 16) | self.minor as i32
    }
}

impl std::fmt::Display for FormatVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("empty stream")]
    Empty,
    #[error("stream truncated inside the header")]
    TruncatedHeader,
    #[error("unsupported region save version {version} (XaeroTools reads up to 8.8{hint})")]
    UnsupportedVersion {
        version: FormatVersion,
        /// True when the file is *newer* than we support (update us, not the file).
        newer: bool,
        hint: &'static str,
    },
    #[error("zip container error: {0}")]
    Zip(String),
    #[error("region stream is {bytes} bytes, over the {limit}-byte limit")]
    TooLarge { bytes: u64, limit: u64 },
    #[error("invalid NBT in state palette: {0}")]
    Nbt(String),
    #[error("re-encoded region does not read back whole ({0})")]
    Reencode(String),
}

/// The save version of a region file, read from its container without
/// inflating or decoding the rest — cheap enough to ask of every file in a
/// layer. Pre-versioned saves report 0.0; a version newer than the decoder
/// reads is returned, not refused.
pub fn peek_region_version(container: &[u8]) -> Result<FormatVersion, CodecError> {
    // 0xFF marker + the version word.
    reader::stream_version(&zipio::read_region_prefix(container, 5)?)
}

/// Confirms that `stream`, the encoder's output for `region`, reads back as
/// the whole region. [`decode_region`] alone cannot tell: past the header it
/// reports a desynchronised stream as `Ok`, with `truncated` or `trailing`
/// set.
pub fn check_encoded(region: &DecodedRegion, stream: &[u8]) -> Result<(), CodecError> {
    let tiles = |dr: &DecodedRegion| -> usize {
        dr.region
            .chunks
            .iter()
            .map(|(_, c)| c.tiles.iter().flatten().count())
            .sum()
    };
    let back = decode_region(stream)?;
    if back.truncated || back.trailing != 0 {
        return Err(CodecError::Reencode(format!(
            "truncated={} trailing={}",
            back.truncated, back.trailing
        )));
    }
    if tiles(&back) != tiles(region) {
        return Err(CodecError::Reencode(format!(
            "{} tiles in, {} tiles back",
            tiles(region),
            tiles(&back)
        )));
    }
    Ok(())
}

impl CodecError {
    pub(crate) fn unsupported(version: FormatVersion) -> Self {
        let newer = version.major > 8 || version.minor > 8;
        CodecError::UnsupportedVersion {
            version,
            newer,
            hint: if newer {
                "; update XaeroTools to read this file"
            } else {
                ""
            },
        }
    }
}

/// Cursor over the raw stream. All multi-byte reads are big-endian
/// (Java DataOutputStream convention).
pub(crate) struct Rd<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}

/// Unexpected end of stream marker (not an error type: truncation is a
/// tolerated condition surfaced via `DecodedRegion::truncated`).
pub(crate) struct Eof;

impl<'a> Rd<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Rd { buf, pos: 0 }
    }
    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    #[inline]
    pub fn u8(&mut self) -> Result<u8, Eof> {
        let b = *self.buf.get(self.pos).ok_or(Eof)?;
        self.pos += 1;
        Ok(b)
    }
    #[inline]
    pub fn u16(&mut self) -> Result<u16, Eof> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    #[inline]
    pub fn i32(&mut self) -> Result<i32, Eof> {
        let b = self.take(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Eof> {
        if self.remaining() < n {
            return Err(Eof);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
}

/// Big-endian write helpers for the encoder.
pub(crate) trait WrExt {
    fn w_u8(&mut self, v: u8);
    fn w_u16(&mut self, v: u16);
    fn w_i32(&mut self, v: i32);
}

impl WrExt for Vec<u8> {
    #[inline]
    fn w_u8(&mut self, v: u8) {
        self.push(v);
    }
    #[inline]
    fn w_u16(&mut self, v: u16) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    #[inline]
    fn w_i32(&mut self, v: i32) {
        self.extend_from_slice(&v.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY: &[u8] = include_bytes!("../../tests/fixtures/legacy/v0.7_-10000_-1.zip");
    const MAJOR8: &[u8] = include_bytes!("../../tests/fixtures/major8/v8.8_null_-6_1.zip");

    #[test]
    fn peek_reads_the_version_without_decoding() {
        let v = |bytes: &[u8]| peek_region_version(bytes).map(|v| (v.major, v.minor));
        assert_eq!(v(LEGACY).unwrap(), (0, 7));
        assert_eq!(v(MAJOR8).unwrap(), (8, 8));
        // A bare stream, and one whose first byte is already a chunk marker.
        assert_eq!(v(&[0xFF, 0x00, 0x07, 0x00, 0x08, 0x23]).unwrap(), (7, 8));
        assert_eq!(v(&[0x23, 0xFF, 0xFF]).unwrap(), (0, 0));
        // A version the decoder refuses is still reported, so a caller can
        // tell "too new" from "not a region".
        assert_eq!(v(&[0xFF, 0x00, 0x09, 0x00, 0x08]).unwrap(), (9, 8));
        assert!(matches!(v(&[]), Err(CodecError::Empty)));
        assert!(matches!(
            v(&[0xFF, 0x00, 0x07]),
            Err(CodecError::TruncatedHeader)
        ));
    }

    #[test]
    fn check_encoded_catches_what_decode_tolerates() {
        let region = decode_region(&read_region_container(LEGACY).unwrap()).unwrap();
        let stream = encode_region(&region);
        check_encoded(&region, &stream).unwrap();

        // Cut mid-tile: decode_region still answers Ok, with `truncated` set.
        let cut = &stream[..stream.len() - 3];
        assert!(decode_region(cut).is_ok());
        assert!(matches!(
            check_encoded(&region, cut),
            Err(CodecError::Reencode(_))
        ));

        // A stream that reads cleanly but carries fewer tiles than it should.
        let mut fewer = region.clone();
        fewer.region.chunks.pop();
        let short = encode_region(&fewer);
        assert!(matches!(
            check_encoded(&region, &short),
            Err(CodecError::Reencode(_))
        ));
    }
}
