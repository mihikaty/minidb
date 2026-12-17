//! The on-disk format of one write-ahead log record.
//!
//! ```text
//! ┌─────────┬─────────┬─────────┬──────┬─────────┬─────┬───────────┬───────┐
//! │ crc32c  │ length  │ seq     │ type │ key len │ key │ value len │ value │
//! │ u32     │ u32     │ u64     │ u8   │ u32     │ ... │ u32       │ ...   │
//! └─────────┴─────────┴─────────┴──────┴─────────┴─────┴───────────┴───────┘
//!   header (8 bytes)    payload (`length` bytes)
//!                                                   (value fields: puts only)
//! ```
//!
//! - All integers are little-endian.
//! - `length` is the number of payload bytes after the header.
//! - `crc32c` covers the length field AND the payload, so a corrupted
//!   length is caught too, not just corrupted data.
//! - `type` is 1 for a put, 2 for a delete. Deletes have no value fields.
//!
//! This format is a promise to every log file ever written. Changing it
//! means old files can't be read, so treat edits here as a migration.

use crate::error::{Error, Result};

/// Largest key we accept. Keys are copied around a lot (indexes, merges),
/// so they should stay small.
pub(crate) const MAX_KEY_LEN: usize = 64 * 1024;

/// Largest value we accept. Replay loads a whole record into memory, so an
/// unbounded value could exhaust memory on startup.
pub(crate) const MAX_VALUE_LEN: usize = 16 * 1024 * 1024;

const HEADER_LEN: usize = 4 + 4; // crc32c + length

/// Largest payload a valid record can have. A decoded `length` above this
/// can only be garbage, so it's reported as corruption immediately instead
/// of waiting for 4 GB of bytes that will never arrive.
const MAX_PAYLOAD_LEN: usize = 8 + 1 + 4 + MAX_KEY_LEN + 4 + MAX_VALUE_LEN;

const TYPE_PUT: u8 = 1;
const TYPE_DELETE: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    /// Increases by one for every write. Gives every write a definite
    /// order, which snapshots and transactions will need later.
    pub seq: u64,
    pub op: Op,
}

/// What `decode` found at the start of a buffer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decoded {
    /// A complete, valid record, and how many bytes it used.
    Record(Record, usize),
    /// The buffer ends partway through a record. At the end of a log file
    /// this is what a crash mid-write looks like (a "torn" record).
    Incomplete,
}

/// Append the encoded record to `out`.
///
/// Assumes sizes were already checked against `MAX_KEY_LEN` and
/// `MAX_VALUE_LEN` (the `Db` API does that), so every length fits in a u32.
pub(crate) fn encode(record: &Record, out: &mut Vec<u8>) {
    let start = out.len();

    // Reserve the header; fill it in once the payload length is known.
    out.extend_from_slice(&[0u8; HEADER_LEN]);

    out.extend_from_slice(&record.seq.to_le_bytes());
    match &record.op {
        Op::Put { key, value } => {
            out.push(TYPE_PUT);
            put_bytes(out, key);
            put_bytes(out, value);
        }
        Op::Delete { key } => {
            out.push(TYPE_DELETE);
            put_bytes(out, key);
        }
    }

    let payload_len = (out.len() - start - HEADER_LEN) as u32;
    out[start + 4..start + 8].copy_from_slice(&payload_len.to_le_bytes());

    let crc = crc32c::crc32c(&out[start + 4..]);
    out[start..start + 4].copy_from_slice(&crc.to_le_bytes());
}

/// Try to decode one record from the start of `buf`.
///
/// - `Ok(Decoded::Record(..))`: a valid record.
/// - `Ok(Decoded::Incomplete)`: not enough bytes yet.
/// - `Err(Error::Corruption(..))`: the bytes are present but wrong.
///
/// Deciding what an incomplete or corrupt record *means* (torn tail versus
/// real damage) depends on where it is in the file, so that's left to
/// replay (Task 2.4).
pub(crate) fn decode(buf: &[u8]) -> Result<Decoded> {
    let Some((stored_crc, payload_len)) = read_header(buf) else {
        return Ok(Decoded::Incomplete);
    };

    if payload_len > MAX_PAYLOAD_LEN {
        return Err(corrupt(format!(
            "record length {payload_len} exceeds the maximum {MAX_PAYLOAD_LEN}"
        )));
    }

    let total = HEADER_LEN + payload_len;
    if buf.len() < total {
        return Ok(Decoded::Incomplete);
    }

    // Check the checksum before trusting a single byte of the payload.
    let actual_crc = crc32c::crc32c(&buf[4..total]);
    if actual_crc != stored_crc {
        return Err(corrupt(format!(
            "checksum mismatch: stored {stored_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }

    let mut r = Reader::new(&buf[HEADER_LEN..total]);
    let seq = r.u64()?;
    let op = match r.u8()? {
        TYPE_PUT => {
            let key = r.bytes(MAX_KEY_LEN, "key")?;
            let value = r.bytes(MAX_VALUE_LEN, "value")?;
            Op::Put { key, value }
        }
        TYPE_DELETE => Op::Delete {
            key: r.bytes(MAX_KEY_LEN, "key")?,
        },
        other => return Err(corrupt(format!("unknown record type {other}"))),
    };

    // A checksum match with leftover bytes means a bug in the encoder, not
    // disk damage, but it's still a record we can't trust.
    if !r.is_empty() {
        return Err(corrupt("record has trailing bytes".into()));
    }

    Ok(Decoded::Record(Record { seq, op }, total))
}

/// Read the checksum and payload length from the start of `buf`, or `None`
/// if fewer than 8 bytes are there.
pub(crate) fn read_header(buf: &[u8]) -> Option<(u32, usize)> {
    let (crc, rest) = buf.split_first_chunk::<4>()?;
    let (len, _) = rest.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*crc), u32::from_le_bytes(*len) as usize))
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn corrupt(msg: String) -> Error {
    Error::Corruption(format!("WAL record: {msg}"))
}

/// Reads fields from a payload whose checksum already passed. Any read past
/// the end means the lengths inside the record disagree with each other.
struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.buf.len() < n {
            return Err(corrupt("field runs past the end of the record".into()));
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(head)
    }

    /// Read exactly `N` bytes as a fixed-size array.
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (head, rest) = self
            .buf
            .split_first_chunk::<N>()
            .ok_or_else(|| corrupt("field runs past the end of the record".into()))?;
        self.buf = rest;
        Ok(*head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn bytes(&mut self, max: usize, what: &str) -> Result<Vec<u8>> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(corrupt(format!("{what} length {len} exceeds {max}")));
        }
        Ok(self.take(len)?.to_vec())
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(seq: u64, key: &[u8], value: &[u8]) -> Record {
        Record {
            seq,
            op: Op::Put {
                key: key.to_vec(),
                value: value.to_vec(),
            },
        }
    }

    fn del(seq: u64, key: &[u8]) -> Record {
        Record {
            seq,
            op: Op::Delete { key: key.to_vec() },
        }
    }

    fn encoded(record: &Record) -> Vec<u8> {
        let mut out = Vec::new();
        encode(record, &mut out);
        out
    }

    fn roundtrip(record: Record) {
        let bytes = encoded(&record);
        assert_eq!(
            decode(&bytes).unwrap(),
            Decoded::Record(record, bytes.len())
        );
    }

    #[test]
    fn crc32c_matches_the_standard_test_vector() {
        // Guards against accidentally switching to plain CRC32, which
        // gives 0xCBF43926 for the same input.
        assert_eq!(crc32c::crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn roundtrips_put_delete_and_edge_cases() {
        roundtrip(put(1, b"name", b"mihika"));
        roundtrip(del(2, b"name"));
        roundtrip(put(3, b"k", b""));
        roundtrip(put(4, b"", b"empty key"));
        roundtrip(put(5, &[0xff, 0x00, 0x7f], &[0, 1, 2]));
        roundtrip(put(u64::MAX, b"max seq", b"v"));
    }

    #[test]
    fn layout_is_exactly_as_documented() {
        let bytes = encoded(&put(7, b"ab", b"xyz"));
        // payload: seq(8) + type(1) + key len(4) + key(2) + value len(4) + value(3)
        let payload_len: u32 = 8 + 1 + 4 + 2 + 4 + 3;
        assert_eq!(bytes.len(), HEADER_LEN + payload_len as usize);
        assert_eq!(&bytes[4..8], &payload_len.to_le_bytes());
        assert_eq!(&bytes[8..16], &7u64.to_le_bytes());
        assert_eq!(bytes[16], TYPE_PUT);
        assert_eq!(&bytes[17..21], &2u32.to_le_bytes());
        assert_eq!(&bytes[21..23], b"ab");
        assert_eq!(&bytes[23..27], &3u32.to_le_bytes());
        assert_eq!(&bytes[27..30], b"xyz");
        assert_eq!(&bytes[0..4], &crc32c::crc32c(&bytes[4..]).to_le_bytes());
    }

    #[test]
    fn decodes_back_to_back_records_in_order() {
        let a = put(1, b"a", b"1");
        let b = del(2, b"a");
        let mut buf = encoded(&a);
        encode(&b, &mut buf);

        let Decoded::Record(got_a, used) = decode(&buf).unwrap() else {
            panic!("expected first record");
        };
        assert_eq!(got_a, a);
        assert_eq!(
            decode(&buf[used..]).unwrap(),
            Decoded::Record(b, buf.len() - used)
        );
    }

    #[test]
    fn every_truncation_is_incomplete_not_corrupt() {
        // Simulates a crash at every possible point during the write.
        let bytes = encoded(&put(1, b"key", b"value"));
        for cut in 0..bytes.len() {
            assert_eq!(
                decode(&bytes[..cut]).unwrap(),
                Decoded::Incomplete,
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn every_single_bit_flip_is_rejected() {
        // Flip each bit of the record in turn. The decoder must never hand
        // back a record. Flips in the length field may read as Incomplete
        // (the length now claims more bytes than exist) rather than
        // Corruption; replay decides what that means by position.
        let original = encoded(&put(42, b"key", b"value"));
        for byte in 0..original.len() {
            for bit in 0..8 {
                let mut bytes = original.clone();
                bytes[byte] ^= 1 << bit;
                let result = decode(&bytes);
                assert!(
                    !matches!(result, Ok(Decoded::Record(..))),
                    "flip at byte {byte} bit {bit} was accepted: {result:?}"
                );
            }
        }
    }

    #[test]
    fn absurd_length_is_corruption_immediately() {
        let mut bytes = encoded(&put(1, b"k", b"v"));
        bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(decode(&bytes), Err(Error::Corruption(_))));
    }

    /// Builds a record by hand with a valid checksum, to test what happens
    /// past the checksum check.
    fn with_valid_crc(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; HEADER_LEN];
        out[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        let crc = crc32c::crc32c(&out[4..]);
        out[0..4].copy_from_slice(&crc.to_le_bytes());
        out
    }

    #[test]
    fn unknown_type_is_corruption() {
        let mut payload = 1u64.to_le_bytes().to_vec();
        payload.push(99);
        assert!(matches!(
            decode(&with_valid_crc(&payload)),
            Err(Error::Corruption(_))
        ));
    }

    #[test]
    fn inner_length_running_past_the_end_is_corruption() {
        let mut payload = 1u64.to_le_bytes().to_vec();
        payload.push(TYPE_DELETE);
        payload.extend_from_slice(&100u32.to_le_bytes()); // claims 100-byte key
        payload.extend_from_slice(b"short");
        assert!(matches!(
            decode(&with_valid_crc(&payload)),
            Err(Error::Corruption(_))
        ));
    }

    #[test]
    fn trailing_bytes_inside_a_record_are_corruption() {
        let mut payload = 1u64.to_le_bytes().to_vec();
        payload.push(TYPE_DELETE);
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(b"k");
        payload.extend_from_slice(b"extra");
        assert!(matches!(
            decode(&with_valid_crc(&payload)),
            Err(Error::Corruption(_))
        ));
    }
}
