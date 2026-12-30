//! What the writers write. A batch is a pure function of the seed and its
//! position, so the journal only has to record *how many* batches each writer
//! had acknowledged: the parent regenerates their contents.

use bytes::Bytes;
use estrato_engine::Op;
use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};

#[derive(Debug, Clone, Copy)]
pub struct Workload {
    pub seed: u64,
    /// Keys owned by each writer. Writers never share a key, so the order
    /// between them does not matter.
    pub keys: u32,
    pub max_ops: u32,
}

impl Workload {
    pub fn key(writer: u32, index: u32) -> Bytes {
        format!("w{writer}:{index:06}").into()
    }

    /// Batch number `index` of `writer` in `cycle`.
    pub fn batch(&self, cycle: u32, writer: u32, index: u32) -> Vec<Op> {
        let mut rng =
            StdRng::seed_from_u64(mix(&[self.seed, cycle.into(), writer.into(), index.into()]));
        let ops = rng.random_range(1..=self.max_ops);
        (0..ops)
            .map(|op| {
                let key = Self::key(writer, rng.random_range(0..self.keys));
                if rng.random_ratio(1, 5) {
                    Op::Delete { key }
                } else {
                    let value = value(&mut rng, [cycle, writer, index, op]);
                    Op::Put { key, value }
                }
            })
            .collect()
    }
}

/// Mostly small values, with a few that span many pages so that a kill can land
/// in the middle of a record. The position at the front makes every value
/// unique, so an old one cannot pass for a new one.
fn value(rng: &mut StdRng, position: [u32; 4]) -> Bytes {
    let len = match rng.random_range(0..1000) {
        0..2 => rng.random_range(64 << 10..256 << 10),
        2..50 => rng.random_range(1 << 10..8 << 10),
        50..80 => return Bytes::new(),
        _ => rng.random_range(16..256),
    };
    let mut value = vec![0; len];
    rng.fill_bytes(&mut value);
    for (chunk, part) in value.as_chunks_mut::<4>().0.iter_mut().zip(position) {
        *chunk = part.to_le_bytes();
    }
    value.into()
}

fn mix(parts: &[u64]) -> u64 {
    parts.iter().fold(0, |state, part| {
        let mut x = (state ^ part).wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKLOAD: Workload = Workload {
        seed: 1,
        keys: 8,
        max_ops: 4,
    };

    #[test]
    fn the_same_position_gives_the_same_batch() {
        assert_eq!(WORKLOAD.batch(3, 1, 7), WORKLOAD.batch(3, 1, 7));
        assert_ne!(WORKLOAD.batch(3, 1, 7), WORKLOAD.batch(3, 1, 8));
    }

    #[test]
    fn a_writer_stays_in_its_own_keys() {
        for index in 0..100 {
            for op in WORKLOAD.batch(0, 2, index) {
                assert!(op.key().starts_with(b"w2:"));
            }
        }
    }
}
