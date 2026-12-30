//! What each connection sends: the ingest of its share of the keys, or the
//! read and update mix of a scenario.

use std::sync::Arc;

use rand::rngs::SmallRng;
use rand::{Rng, RngExt, SeedableRng};

use crate::cli::{Distribution, Scenario};
use crate::keys::{self, KeyPicker};
use crate::resp;

/// Values are slices of one block of random bytes: incompressible, and free to
/// produce while the clock is running.
#[derive(Debug, Clone)]
pub struct Values {
    pool: Arc<[u8]>,
    size: usize,
}

const OFFSETS: usize = 4096;

impl Values {
    pub fn new(size: usize, seed: u64) -> Self {
        let mut pool = vec![0; size + OFFSETS];
        SmallRng::seed_from_u64(seed).fill_bytes(&mut pool);
        Self {
            pool: pool.into(),
            size,
        }
    }

    fn get(&self, pick: u64) -> &[u8] {
        let offset = (pick % OFFSETS as u64) as usize;
        &self.pool[offset..offset + self.size]
    }
}

#[derive(Debug)]
pub enum Source {
    /// Writes keys `next`, `next + step`, ... below `keys`.
    Load {
        next: u64,
        step: u64,
        keys: u64,
        values: Values,
        key: Vec<u8>,
    },
    Mix {
        picker: KeyPicker,
        read_percent: u32,
        absent: bool,
        values: Values,
        key: Vec<u8>,
    },
}

impl Source {
    pub fn load(connection: u64, connections: u64, keys: u64, values: Values) -> Self {
        Self::Load {
            next: connection,
            step: connections,
            keys,
            values,
            key: Vec::new(),
        }
    }

    pub fn mix(
        scenario: Scenario,
        distribution: Distribution,
        keys: u64,
        seed: u64,
        values: Values,
    ) -> anyhow::Result<Self> {
        let read_percent = match scenario {
            Scenario::A => 50,
            Scenario::B => 95,
            Scenario::C | Scenario::Absent => 100,
        };
        Ok(Self::Mix {
            picker: KeyPicker::new(keys, distribution, seed)?,
            read_percent,
            absent: scenario == Scenario::Absent,
            values,
            key: Vec::new(),
        })
    }

    /// Appends the next request to `out`. False when there is none left.
    pub fn write_next(&mut self, out: &mut Vec<u8>) -> bool {
        match self {
            Self::Load {
                next,
                step,
                keys,
                values,
                key,
            } => {
                if *next >= *keys {
                    return false;
                }
                key.clear();
                keys::write_existing(key, *next);
                resp::set(out, key, values.get(*next));
                *next += *step;
            }
            Self::Mix {
                picker,
                read_percent,
                absent,
                values,
                key,
            } => {
                let index = picker.pick();
                key.clear();
                if *absent {
                    keys::write_absent(key, index);
                } else {
                    keys::write_existing(key, index);
                }
                if picker.rng.random_range(0..100) < *read_percent {
                    resp::get(out, key);
                } else {
                    resp::set(out, key, values.get(picker.rng.random()));
                }
            }
        }
        true
    }

    /// Requests that will never be sent, for a source with an end.
    pub fn remaining(&self) -> u64 {
        match self {
            Self::Load {
                next, step, keys, ..
            } => keys.saturating_sub(*next).div_ceil(*step),
            Self::Mix { .. } => 0,
        }
    }
}
