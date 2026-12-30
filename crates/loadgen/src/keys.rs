//! Key space. Every key has 16 bytes. An absent key sorts right after an
//! existing one, so a table cannot rule it out by its key range and the bloom
//! filter has to do the work.

use std::io::Write;

use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use rand_distr::{Distribution as _, Zipf};

use crate::cli::Distribution;

/// Skew of the zipfian distribution, as in YCSB.
const ZIPFIAN_CONSTANT: f64 = 0.99;

pub fn write_existing(out: &mut Vec<u8>, index: u64) {
    write_key(out, index, 0);
}

pub fn write_absent(out: &mut Vec<u8>, index: u64) {
    write_key(out, index, 1);
}

fn write_key(out: &mut Vec<u8>, index: u64, suffix: u8) {
    // Writing to a `Vec` cannot fail.
    let _ = write!(out, "key:{index:011}{suffix}");
}

/// Picks key indexes below `keys`.
#[derive(Debug)]
pub struct KeyPicker {
    keys: u64,
    zipf: Option<Zipf<f64>>,
    pub rng: SmallRng,
}

impl KeyPicker {
    pub fn new(keys: u64, distribution: Distribution, seed: u64) -> anyhow::Result<Self> {
        anyhow::ensure!(keys > 0, "--keys must be at least 1");
        let zipf = match distribution {
            Distribution::Zipfian => Some(Zipf::new(keys as f64, ZIPFIAN_CONSTANT)?),
            Distribution::Uniform => None,
        };
        Ok(Self {
            keys,
            zipf,
            rng: SmallRng::seed_from_u64(seed),
        })
    }

    pub fn pick(&mut self) -> u64 {
        match &self.zipf {
            // Scrambled, so that the popular keys are spread over the key space
            // and not packed in its first block.
            Some(zipf) => fnv1a(zipf.sample(&mut self.rng) as u64 - 1) % self.keys,
            None => self.rng.random_range(0..self.keys),
        }
    }
}

fn fnv1a(value: u64) -> u64 {
    value
        .to_le_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    fn existing(index: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_existing(&mut out, index);
        out
    }

    #[test]
    fn keys_have_16_bytes_and_interleave() {
        let mut absent = Vec::new();
        write_absent(&mut absent, 7);
        assert_eq!(existing(9_999_999).len(), 16);
        assert!(existing(7) < absent && absent < existing(8));
    }

    fn share_of_the_hottest_key(distribution: Distribution) -> f64 {
        let mut picker = KeyPicker::new(10_000, distribution, 1).unwrap();
        let mut counts = HashMap::new();
        for _ in 0..100_000 {
            *counts.entry(picker.pick()).or_insert(0u32) += 1;
        }
        f64::from(*counts.values().max().unwrap()) / 100_000.0
    }

    #[test]
    fn zipfian_is_skewed_and_uniform_is_not() {
        assert!(share_of_the_hottest_key(Distribution::Zipfian) > 0.05);
        assert!(share_of_the_hottest_key(Distribution::Uniform) < 0.001);
    }

    proptest! {
        #[test]
        fn picks_stay_inside_the_dataset(keys in 1u64..1_000_000, seed: u64, zipfian: bool) {
            let distribution =
                if zipfian { Distribution::Zipfian } else { Distribution::Uniform };
            let mut picker = KeyPicker::new(keys, distribution, seed).unwrap();
            for _ in 0..200 {
                prop_assert!(picker.pick() < keys);
            }
        }
    }
}
