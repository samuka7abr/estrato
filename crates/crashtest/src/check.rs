//! The expected contents of the store and the comparison after a kill.

use std::collections::BTreeMap;

use anyhow::bail;
use bytes::Bytes;
use estrato_engine::Op;

use crate::workload::Workload;

#[derive(Debug, Default)]
pub struct Model {
    entries: BTreeMap<Bytes, Bytes>,
}

impl Model {
    /// A batch that was acknowledged: the store must have it from now on.
    pub fn apply(&mut self, batch: &[Op]) {
        for op in batch {
            match op {
                Op::Put { key, value } => self.entries.insert(key.clone(), value.clone()),
                Op::Delete { key } => self.entries.remove(key),
            };
        }
    }

    /// Reads every key of `writer` and compares. `in_flight` is the one batch
    /// that was being written at the kill: the store may hold all of it or none
    /// of it. Returns whether it was found applied, and adopts it if so.
    pub fn check(
        &mut self,
        writer: u32,
        keys: u32,
        in_flight: &[Op],
        mut get: impl FnMut(&[u8]) -> anyhow::Result<Option<Bytes>>,
    ) -> anyhow::Result<bool> {
        let mut after = Model::default();
        for op in in_flight {
            if let Some(value) = self.entries.get(op.key()) {
                after.entries.insert(op.key().clone(), value.clone());
            }
        }
        after.apply(in_flight);

        // Keys where only one of the two states explains what was read.
        let (mut without, mut with) = (None, None);
        for index in 0..keys {
            let key = Workload::key(writer, index);
            let found = get(&key)?;
            let before = self.entries.get(&key);
            let applied = if in_flight.iter().any(|op| *op.key() == key) {
                after.entries.get(&key)
            } else {
                before
            };
            if found.as_ref() != before && found.as_ref() != applied {
                bail!(
                    "key {key:?}: expected {}, found {}",
                    describe(before),
                    describe(found.as_ref())
                );
            }
            if found.as_ref() != applied {
                without.get_or_insert(key);
            } else if found.as_ref() != before {
                with.get_or_insert(key);
            }
        }
        match (without, with) {
            (Some(without), Some(with)) => {
                bail!("batch in flight applied in part: {with:?} has it, {without:?} does not")
            }
            (None, Some(_)) => {
                self.apply(in_flight);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// Values can be large: show the length and the position stamped at the front.
fn describe(value: Option<&Bytes>) -> String {
    match value {
        None => "nothing".into(),
        Some(value) => format!(
            "{} bytes starting {:02x?}",
            value.len(),
            &value[..value.len().min(16)]
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(index: u32, value: &str) -> Op {
        Op::Put {
            key: Workload::key(0, index),
            value: Bytes::copy_from_slice(value.as_bytes()),
        }
    }

    fn delete(index: u32) -> Op {
        Op::Delete {
            key: Workload::key(0, index),
        }
    }

    /// Checks a store holding `store` against a model that acknowledged `acked`.
    fn check(acked: &[Op], in_flight: &[Op], store: &[Op]) -> anyhow::Result<bool> {
        let mut model = Model::default();
        model.apply(acked);
        let mut found = Model::default();
        found.apply(store);
        model.check(0, 4, in_flight, |key| Ok(found.entries.get(key).cloned()))
    }

    #[test]
    fn an_acknowledged_write_must_survive() {
        let acked = [put(0, "a"), put(1, "b")];
        assert!(!check(&acked, &[], &acked).unwrap());
        assert!(check(&acked, &[], &acked[..1]).is_err());
    }

    #[test]
    fn an_old_value_and_a_deleted_key_must_not_come_back() {
        assert!(check(&[put(0, "1"), put(0, "2")], &[], &[put(0, "1")]).is_err());
        assert!(check(&[put(0, "1"), delete(0)], &[], &[put(0, "1")]).is_err());
    }

    #[test]
    fn a_key_never_written_must_be_absent() {
        assert!(check(&[], &[], &[put(3, "x")]).is_err());
    }

    #[test]
    fn the_batch_in_flight_is_applied_whole_or_not_at_all() {
        let acked = [put(0, "old"), put(1, "old")];
        let in_flight = [put(0, "new"), delete(1), put(2, "new")];
        let all: Vec<Op> = acked.iter().chain(&in_flight).cloned().collect();
        assert!(!check(&acked, &in_flight, &acked).unwrap());
        assert!(check(&acked, &in_flight, &all).unwrap());
        assert!(check(&acked, &in_flight, &[put(0, "new"), put(1, "old")]).is_err());
        assert!(check(&acked, &in_flight, &[put(0, "old")]).is_err());
    }

    #[test]
    fn an_applied_batch_becomes_the_expectation() {
        let mut model = Model::default();
        let written = Workload::key(0, 0);
        model
            .check(0, 4, &[put(0, "a")], |key| {
                Ok((key == written).then(|| Bytes::from_static(b"a")))
            })
            .unwrap();
        assert!(model.check(0, 4, &[], |_| Ok(None)).is_err());
    }
}
