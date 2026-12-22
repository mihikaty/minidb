//! Bloom filters: a compact way for a table to say "I definitely don't have
//! this key" without reading a data block.
//!
//! A filter is an array of `m` bits, all zero to start. Adding a key sets `k`
//! of them, picked by hashing the key. Asking about a key checks the same `k`
//! bits: if any is zero, the key was never added. If all are one, the key is
//! *probably* there, but other keys may have set those bits by chance (a false
//! positive). There are never false negatives, which is what makes it safe to
//! skip a table on a "no".
//!
//! With `b` bits per key and `k` probes, the chance of a false positive is
//! about `(1 - e^(-k/b))^k`. It is smallest when `k = b × ln 2`. At 10 bits
//! per key that gives `k = 7` and a rate of about 0.82%: one wasted block
//! read per 120 lookups of absent keys, for 1.25 bytes per key.
//!
//! ```text
//! filter block: bits (m / 8 bytes) | k u8 | crc32c u32
//! ```
//!
//! Bit `i` is bit `i % 8` of byte `i / 8`. The hash function and the probe
//! formula below are part of the file format: changing either would make
//! existing filters answer "no" for keys they hold, so they must never change
//! without a new table version.

use super::corrupt;
use crate::error::Result;

/// How many filter bits to spend on each key. 10 is the usual choice
/// (LevelDB, RocksDB): going to 15 would cut false positives about tenfold,
/// but a filter rarely matters past 1% because the read it saves is then rare.
pub(crate) const BITS_PER_KEY: usize = 10;

/// A filter never has fewer bits than this, so a table with a handful of keys
/// still gets a usable filter instead of one that says "maybe" to everything.
const MIN_BITS: usize = 64;

/// Probes above this add cost without lowering the rate; a stored `k` above it
/// can only be damage.
const MAX_PROBES: u8 = 30;

/// The best number of probes for `bits_per_key`: `bits_per_key × ln 2`,
/// rounded. Integer arithmetic, so it gives the same answer on every machine.
fn probes_for(bits_per_key: usize) -> u8 {
    let k = (bits_per_key * 693 + 500) / 1000;
    k.clamp(1, usize::from(MAX_PROBES)) as u8
}

/// A 64-bit hash of `key`: FNV-1a over the bytes, then the splitmix64
/// finalizer.
///
/// FNV-1a is short enough to read in one go, but similar keys ("key001",
/// "key002") get similar hashes. The finalizer mixes every input bit into
/// every output bit, so the probe positions of similar keys look unrelated.
///
/// Not `std::hash::DefaultHasher`: its algorithm may change between Rust
/// versions, and these hashes are stored on disk (as bit positions).
pub(crate) fn hash(key: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in key {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// The bit positions for a key with hash `h`, in a filter of `m` bits.
///
/// Computing `k` independent hashes would be slow, so this uses double
/// hashing (Kirsch and Mitzenmacher, 2006): positions `h1 + i × h2` for
/// `i = 0..k`, from the two halves of one hash. They showed this gives the
/// same false-positive rate as truly independent hashes.
fn positions(h: u64, k: u8, m: u64) -> impl Iterator<Item = u64> {
    let h1 = h & 0xffff_ffff;
    // `| 1` so the step is never 0, which would put every probe on one bit.
    let h2 = (h >> 32) | 1;
    (0..u64::from(k)).map(move |i| h1.wrapping_add(i.wrapping_mul(h2)) % m)
}

/// Collects key hashes while a table is written, and builds the filter at
/// the end, once the number of keys (and so the filter size) is known.
#[derive(Debug, Default)]
pub(crate) struct Builder {
    hashes: Vec<u64>,
}

impl Builder {
    pub(crate) fn add(&mut self, key: &[u8]) {
        self.hashes.push(hash(key));
    }

    /// The encoded filter: the bit array followed by `k`. The caller adds
    /// the checksum, like for every other block.
    pub(crate) fn finish(&self) -> Vec<u8> {
        let bits = (self.hashes.len() * BITS_PER_KEY).max(MIN_BITS);
        let bytes = bits.div_ceil(8);
        let m = (bytes * 8) as u64;
        let k = probes_for(BITS_PER_KEY);

        let mut out = vec![0u8; bytes + 1];
        for &h in &self.hashes {
            for bit in positions(h, k, m) {
                out[(bit / 8) as usize] |= 1 << (bit % 8);
            }
        }
        out[bytes] = k;
        out
    }
}

/// A decoded filter, held in memory while its table is open.
#[derive(Debug)]
pub(crate) struct Filter {
    bits: Vec<u8>,
    k: u8,
}

impl Filter {
    /// Decode a filter block whose checksum has already been verified.
    pub(crate) fn decode(mut raw: Vec<u8>) -> Result<Self> {
        let k = raw.pop().ok_or_else(|| corrupt("empty filter block"))?;
        if raw.is_empty() || k == 0 || k > MAX_PROBES {
            return Err(corrupt(format!(
                "filter has {} bytes and {k} probes",
                raw.len()
            )));
        }
        Ok(Self { bits: raw, k })
    }

    /// `false` means the key is certainly not in the table. `true` means it
    /// may be.
    pub(crate) fn may_contain(&self, key: &[u8]) -> bool {
        let m = (self.bits.len() * 8) as u64;
        positions(hash(key), self.k, m)
            .all(|bit| self.bits[(bit / 8) as usize] & (1 << (bit % 8)) != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(keys: impl IntoIterator<Item = Vec<u8>>) -> Result<Filter> {
        let mut builder = Builder::default();
        for key in keys {
            builder.add(&key);
        }
        Filter::decode(builder.finish())
    }

    /// The rate the comment at the top promises for the actual filter size.
    fn expected_rate(keys: usize) -> f64 {
        let m = ((keys * BITS_PER_KEY).max(MIN_BITS).div_ceil(8) * 8) as f64;
        let k = f64::from(probes_for(BITS_PER_KEY));
        (1.0 - (-k * keys as f64 / m).exp()).powf(k)
    }

    #[test]
    fn ten_bits_per_key_means_seven_probes() {
        assert_eq!(probes_for(10), 7);
        assert_eq!(probes_for(1), 1);
        assert_eq!(probes_for(1000), MAX_PROBES);
    }

    /// The hash is part of the file format, so pin a few outputs. If this
    /// fails, tables written before the change would lose keys. (The values
    /// were checked against a separate Python version of the same hash.)
    #[test]
    fn hash_never_changes() {
        assert_eq!(hash(b""), 0xf52a_15e9_a9b5_e89b);
        assert_eq!(hash(b"a"), 0x02c0_bdbf_4814_20f8);
        assert_eq!(hash(b"key00000001"), 0x560d_3bb0_c4ed_a889);
    }

    #[test]
    fn every_added_key_is_found() -> Result<()> {
        let keys: Vec<Vec<u8>> = (0..10_000u32).map(|i| i.to_be_bytes().to_vec()).collect();
        let filter = build(keys.clone())?;
        assert!(keys.iter().all(|k| filter.may_contain(k)));
        Ok(())
    }

    #[test]
    fn an_empty_filter_says_no_to_everything() -> Result<()> {
        let filter = build([])?;
        assert_eq!(filter.bits.len(), MIN_BITS / 8);
        assert!(!filter.may_contain(b""));
        assert!(!filter.may_contain(b"anything"));
        Ok(())
    }

    /// Acceptance (4.4): the measured false-positive rate is within 2x of the
    /// target. Checked for three key shapes, because a weak hash shows up on
    /// keys that differ in only a byte or two.
    #[test]
    fn false_positive_rate_is_within_2x_of_target() -> Result<()> {
        const N: u32 = 100_000;
        type Shape = fn(u32) -> Vec<u8>;
        let shapes: [(&str, Shape); 3] = [
            ("big-endian u32", |i| i.to_be_bytes().to_vec()),
            ("padded decimal", |i| format!("key{i:08}").into_bytes()),
            ("little-endian u64", |i| u64::from(i).to_le_bytes().to_vec()),
        ];
        let target = expected_rate(N as usize);
        assert!((0.007..0.0095).contains(&target), "target {target}");

        for (name, shape) in shapes {
            let filter = build((0..N).map(shape))?;
            let positives = (N..2 * N)
                .filter(|&i| filter.may_contain(&shape(i)))
                .count();
            let rate = positives as f64 / f64::from(N);
            assert!(
                rate <= 2.0 * target && rate >= target / 2.0,
                "{name}: {rate:.4} vs target {target:.4}"
            );
        }
        Ok(())
    }

    #[test]
    fn damaged_filters_are_refused() {
        assert!(Filter::decode(vec![]).is_err());
        assert!(Filter::decode(vec![7]).is_err()); // k but no bits
        assert!(Filter::decode(vec![0xff; 9].into_iter().chain([0]).collect()).is_err());
        assert!(Filter::decode(vec![0xff; 8].into_iter().chain([31]).collect()).is_err());
        assert!(Filter::decode(vec![0xff; 8].into_iter().chain([7]).collect()).is_ok());
    }
}
