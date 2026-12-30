//! Bloom filter of a table. Blocked: all the bits of a key are in one line of
//! 64 bytes, so a probe costs one cache miss and not one per bit.
//!
//! It is cut into segments of about [`SEGMENT_KEYS`] keys that follow the data
//! blocks. A table is built with its size unknown, and each segment is sized
//! once its keys are in, so the writer never holds more than a segment of
//! hashes. Format: docs/ARCHITECTURE.md.

use crate::wal::{take, take_array};

const LINE_BYTES: usize = 64;
const LINE_BITS: u32 = 8 * LINE_BYTES as u32;
/// A segment closes at the first block that reaches this many keys.
const SEGMENT_KEYS: usize = 64 << 10;
/// Probes per key above this cost more than they filter.
const MAX_PROBES: u8 = 30;

#[derive(Debug)]
pub(crate) struct Filter {
    /// The lines of every segment, one after the other.
    lines: Vec<u8>,
    /// In the order of their blocks.
    segments: Vec<Segment>,
    probes: u8,
}

#[derive(Debug, Clone, Copy)]
struct Segment {
    first_block: u32,
    first_line: u32,
    lines: u32,
}

/// What the filter keeps of a key. CRC-32C is in hardware and tells short keys
/// apart; the mixer spreads its 32 bits over 64.
fn spread(crc: u32) -> u64 {
    let mut hash = u64::from(crc).wrapping_add(0x9e37_79b9_7f4a_7c15);
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

/// The line of a segment that a hash falls in, from its high half.
fn line_of(hash: u64, lines: u32) -> u32 {
    (((hash >> 32) * u64::from(lines)) >> 32) as u32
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

impl Filter {
    /// Whether `key` may be in `block`. `false` is certain.
    pub(crate) fn may_contain(&self, block: usize, key: &[u8]) -> bool {
        let after = self
            .segments
            .partition_point(|segment| segment.first_block as usize <= block);
        // `decode` and `Builder` start the first segment at block 0.
        let segment = self.segments[after - 1];
        let hash = spread(crc32c::crc32c(key));
        let start = (segment.first_line + line_of(hash, segment.lines)) as usize * LINE_BYTES;
        let line = &self.lines[start..start + LINE_BYTES];
        bits_of(hash, self.probes).all(|(byte, mask)| line[byte] & mask != 0)
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.lines.len() + 8 * self.segments.len() + 1);
        for segment in &self.segments {
            let start = segment.first_line as usize * LINE_BYTES;
            let len = segment.lines as usize * LINE_BYTES;
            bytes.extend_from_slice(&segment.first_block.to_le_bytes());
            bytes.extend_from_slice(&segment.lines.to_le_bytes());
            bytes.extend_from_slice(&self.lines[start..start + len]);
        }
        bytes.push(self.probes);
        bytes
    }

    /// `None` unless `bytes` is a filter for a table of `blocks` blocks.
    pub(crate) fn decode(bytes: &[u8], blocks: usize) -> Option<Self> {
        let (&probes, mut input) = bytes.split_last()?;
        if !(1..=MAX_PROBES).contains(&probes) {
            return None;
        }
        let mut filter = Filter {
            lines: Vec::with_capacity(input.len()),
            segments: Vec::new(),
            probes,
        };
        while !input.is_empty() {
            let first_block = u32::from_le_bytes(take_array(&mut input)?);
            let lines = u32::from_le_bytes(take_array(&mut input)?);
            let follows = match filter.segments.last() {
                Some(last) => first_block > last.first_block,
                None => first_block == 0,
            };
            if !follows || first_block as usize >= blocks || lines == 0 {
                return None;
            }
            let first_line = u32::try_from(filter.lines.len() / LINE_BYTES).ok()?;
            filter
                .lines
                .extend_from_slice(take(&mut input, (lines as usize).checked_mul(LINE_BYTES)?)?);
            filter.segments.push(Segment {
                first_block,
                first_line,
                lines,
            });
        }
        filter.shrink();
        (!filter.segments.is_empty()).then_some(filter)
    }

    fn shrink(&mut self) {
        self.lines.shrink_to_fit();
        self.segments.shrink_to_fit();
    }
}

/// Builds the filter of a table as its keys go by.
#[derive(Debug)]
pub(crate) struct Builder {
    bits_per_key: u8,
    /// CRC of each key of the segment being filled.
    pending: Vec<u32>,
    first_block: u32,
    filter: Filter,
}

impl Builder {
    /// `None` if `bits_per_key` is 0, which turns the filter off.
    pub(crate) fn new(bits_per_key: u8) -> Option<Self> {
        // The best number of probes is bits per key times ln 2.
        let probes = (u32::from(bits_per_key) * 69 / 100).clamp(1, u32::from(MAX_PROBES));
        (bits_per_key > 0).then(|| Self {
            bits_per_key,
            pending: Vec::new(),
            first_block: 0,
            filter: Filter {
                lines: Vec::new(),
                segments: Vec::new(),
                probes: probes as u8,
            },
        })
    }

    pub(crate) fn add(&mut self, key: &[u8]) {
        self.pending.push(crc32c::crc32c(key));
    }

    /// The keys added so far are in the blocks below `next_block`.
    pub(crate) fn block_closed(&mut self, next_block: u32) {
        if self.pending.len() >= SEGMENT_KEYS {
            self.close_segment(next_block);
        }
    }

    fn close_segment(&mut self, next_block: u32) {
        let bits = self.pending.len() as u64 * u64::from(self.bits_per_key);
        let lines = bits.div_ceil(u64::from(LINE_BITS)).max(1) as u32;
        let filter = &mut self.filter;
        let start = filter.lines.len();
        filter.segments.push(Segment {
            first_block: self.first_block,
            first_line: (start / LINE_BYTES) as u32,
            lines,
        });
        filter.lines.resize(start + lines as usize * LINE_BYTES, 0);
        for &crc in &self.pending {
            let hash = spread(crc);
            let line = start + line_of(hash, lines) as usize * LINE_BYTES;
            for (byte, mask) in bits_of(hash, filter.probes) {
                filter.lines[line + byte] |= mask;
            }
        }
        self.pending.clear();
        self.first_block = next_block;
    }

    /// The filter of a table of `blocks` blocks, all closed.
    pub(crate) fn finish(mut self, blocks: u32) -> Filter {
        if !self.pending.is_empty() {
            self.close_segment(blocks);
        }
        self.filter.shrink();
        self.filter
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PER_BLOCK: usize = 8;

    fn key(i: usize) -> Vec<u8> {
        format!("key:{i:011}0").into_bytes()
    }

    /// A filter over `count` keys and the number of blocks they fill.
    fn build(count: usize, bits_per_key: u8) -> (Filter, usize) {
        let mut builder = Builder::new(bits_per_key).unwrap();
        for i in 0..count {
            builder.add(&key(i));
            if i % PER_BLOCK == PER_BLOCK - 1 {
                builder.block_closed((i / PER_BLOCK + 1) as u32);
            }
        }
        let blocks = count.div_ceil(PER_BLOCK);
        (builder.finish(blocks as u32), blocks)
    }

    fn false_positives(filter: &Filter, blocks: usize) -> f64 {
        let tries = 100_000;
        let found = (0..tries)
            .filter(|i| filter.may_contain(i % blocks, format!("other:{i}").as_bytes()))
            .count();
        found as f64 / tries as f64
    }

    #[test]
    fn a_key_that_was_added_is_never_refused_across_segments() {
        let count = 3 * SEGMENT_KEYS + 100;
        let (filter, blocks) = build(count, 10);
        assert_eq!(filter.segments.len(), 4);
        let decoded = Filter::decode(&filter.encode(), blocks).unwrap();
        for i in 0..count {
            assert!(filter.may_contain(i / PER_BLOCK, &key(i)), "{i}");
            assert!(decoded.may_contain(i / PER_BLOCK, &key(i)), "{i}");
        }
        assert!(false_positives(&decoded, blocks) < 0.02);
    }

    #[test]
    fn ten_bits_per_key_pass_about_one_absent_key_in_a_hundred() {
        let (filter, blocks) = build(10_000, 10);
        assert!(filter.lines.len() <= 10_000 * 10 / 8 + LINE_BYTES);
        let rate = false_positives(&filter, blocks);
        assert!(rate < 0.02, "{rate}");
    }

    #[test]
    fn no_bits_no_filter() {
        assert!(Builder::new(0).is_none());
    }

    #[test]
    fn what_is_not_a_filter_is_refused() {
        let (filter, blocks) = build(100, 10);
        let good = filter.encode();
        assert!(Filter::decode(&good, blocks).is_some());
        assert!(Filter::decode(&[], blocks).is_none());
        // No segment.
        assert!(Filter::decode(&[7], blocks).is_none());
        // Cut in the middle of a line.
        assert!(Filter::decode(&good[1..], blocks).is_none());
        let with = |at: usize, byte: u8| {
            let mut bad = good.clone();
            bad[at] = byte;
            Filter::decode(&bad, blocks)
        };
        // Zero probes, too many, a first segment that skips blocks, no lines
        // and more lines than there are.
        assert!(with(good.len() - 1, 0).is_none());
        assert!(with(good.len() - 1, MAX_PROBES + 1).is_none());
        assert!(with(0, 1).is_none());
        assert!(with(4, 0).is_none());
        assert!(with(7, 0xff).is_none());
    }
}
