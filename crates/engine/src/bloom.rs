//! Bloom filter of one index partition. Blocked: all the bits of a key are in
//! one line of 64 bytes, so a probe costs one cache miss and not one per bit.
//! Format: docs/ARCHITECTURE.md.

const LINE_BYTES: usize = 64;
const LINE_BITS: u32 = 8 * LINE_BYTES as u32;
/// Probes per key above this cost more than they filter.
const MAX_PROBES: u8 = 30;

/// What the filter keeps of a key. CRC-32C is in hardware and tells short keys
/// apart; the mixer spreads its 32 bits over 64.
fn spread(crc: u32) -> u64 {
    let mut hash = u64::from(crc).wrapping_add(0x9e37_79b9_7f4a_7c15);
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

/// The line that a hash falls in, from its high half.
fn line_of(hash: u64, lines: usize) -> usize {
    (((hash >> 32) * lines as u64) >> 32) as usize
}

/// Byte and mask of each bit of a hash within its line, from its low half.
fn bits_of(hash: u64, probes: u8) -> impl Iterator<Item = (usize, u8)> {
    let start = hash as u32;
    let step = start.rotate_right(17) | 1;
    (0..u32::from(probes)).map(move |probe| {
        let bit = start.wrapping_add(probe.wrapping_mul(step)) % LINE_BITS;
        ((bit / 8) as usize, 1 << (bit % 8))
    })
}

/// Whether `key` may be among the keys of an encoded filter. `false` is
/// certain. `None` if `filter` is not one.
pub(crate) fn may_contain(filter: &[u8], key: &[u8]) -> Option<bool> {
    let (&probes, lines) = filter.split_last()?;
    let count = lines.len() / LINE_BYTES;
    if !(1..=MAX_PROBES).contains(&probes) || count == 0 || lines.len() % LINE_BYTES != 0 {
        return None;
    }
    let hash = spread(crc32c::crc32c(key));
    let line = &lines[line_of(hash, count) * LINE_BYTES..][..LINE_BYTES];
    Some(bits_of(hash, probes).all(|(byte, mask)| line[byte] & mask != 0))
}

/// Builds the filters of a table, one partition at a time.
#[derive(Debug)]
pub(crate) struct Builder {
    bits_per_key: u8,
    /// CRC of each key of the partition being filled.
    pending: Vec<u32>,
}

impl Builder {
    /// `None` if `bits_per_key` is 0, which turns the filter off.
    pub(crate) fn new(bits_per_key: u8) -> Option<Self> {
        (bits_per_key > 0).then(|| Self {
            bits_per_key,
            pending: Vec::new(),
        })
    }

    pub(crate) fn add(&mut self, key: &[u8]) {
        self.pending.push(crc32c::crc32c(key));
    }

    /// Appends the filter of the keys added since the last call.
    pub(crate) fn finish(&mut self, out: &mut Vec<u8>) {
        // The best number of probes is bits per key times ln 2.
        let probes =
            (u32::from(self.bits_per_key) * 69 / 100).clamp(1, u32::from(MAX_PROBES)) as u8;
        let bits = self.pending.len() as u64 * u64::from(self.bits_per_key);
        let lines = bits.div_ceil(u64::from(LINE_BITS)).max(1) as usize;
        let start = out.len();
        out.resize(start + lines * LINE_BYTES, 0);
        for &crc in &self.pending {
            let hash = spread(crc);
            let line = start + line_of(hash, lines) * LINE_BYTES;
            for (byte, mask) in bits_of(hash, probes) {
                out[line + byte] |= mask;
            }
        }
        out.push(probes);
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(i: usize) -> Vec<u8> {
        format!("key:{i:011}0").into_bytes()
    }

    fn build(count: usize, bits_per_key: u8) -> Vec<u8> {
        let mut builder = Builder::new(bits_per_key).unwrap();
        for i in 0..count {
            builder.add(&key(i));
        }
        let mut filter = Vec::new();
        builder.finish(&mut filter);
        filter
    }

    #[test]
    fn a_key_that_was_added_is_never_refused() {
        for count in [1, 7, 1000, 100_000] {
            let filter = build(count, 10);
            for i in 0..count {
                assert_eq!(may_contain(&filter, &key(i)), Some(true), "{i} of {count}");
            }
        }
    }

    #[test]
    fn ten_bits_per_key_pass_about_one_absent_key_in_a_hundred() {
        let filter = build(1000, 10);
        assert!(filter.len() <= 1000 * 10 / 8 + LINE_BYTES + 1);
        let tries = 100_000;
        let found = (0..tries)
            .filter(|i| may_contain(&filter, format!("other:{i}").as_bytes()) == Some(true))
            .count();
        assert!((found as f64 / f64::from(tries)) < 0.02, "{found}");
    }

    #[test]
    fn a_builder_starts_again_after_each_partition() {
        let mut builder = Builder::new(10).unwrap();
        builder.add(b"first");
        builder.finish(&mut Vec::new());
        builder.add(b"second");
        let mut filter = Vec::new();
        builder.finish(&mut filter);
        assert_eq!(may_contain(&filter, b"second"), Some(true));
        assert_eq!(may_contain(&filter, b"first"), Some(false));
    }

    #[test]
    fn no_bits_no_filter() {
        assert!(Builder::new(0).is_none());
    }

    #[test]
    fn what_is_not_a_filter_is_refused() {
        let good = build(100, 10);
        assert!(may_contain(&good, b"k").is_some());
        assert!(may_contain(&[], b"k").is_none());
        // No line.
        assert!(may_contain(&[7], b"k").is_none());
        // Cut in the middle of a line.
        assert!(may_contain(&good[1..], b"k").is_none());
        for probes in [0, MAX_PROBES + 1] {
            let mut bad = good.clone();
            *bad.last_mut().unwrap() = probes;
            assert!(may_contain(&bad, b"k").is_none());
        }
    }
}
