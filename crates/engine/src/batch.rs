use bytes::Bytes;

use crate::{Error, MAX_KEY_LEN, MAX_VALUE_LEN, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Put { key: Bytes, value: Bytes },
    Delete { key: Bytes },
}

impl Op {
    pub fn key(&self) -> &Bytes {
        match self {
            Op::Put { key, .. } | Op::Delete { key } => key,
        }
    }
}

/// Writes that become durable and visible together: one batch is one record in
/// the log, so recovery applies all of it or none.
///
/// Sizes are checked when an operation is added, so a batch is always valid.
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    ops: Vec<Op>,
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, key: impl Into<Bytes>, value: impl Into<Bytes>) -> Result<()> {
        let (key, value) = (key.into(), value.into());
        check_key(&key)?;
        if value.len() > MAX_VALUE_LEN {
            return Err(Error::ValueTooLarge(value.len()));
        }
        self.ops.push(Op::Put { key, value });
        Ok(())
    }

    pub fn delete(&mut self, key: impl Into<Bytes>) -> Result<()> {
        let key = key.into();
        check_key(&key)?;
        self.ops.push(Op::Delete { key });
        Ok(())
    }

    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Empties the batch and keeps its allocation, for the next group.
    pub fn clear(&mut self) {
        self.ops.clear();
    }
}

fn check_key(key: &[u8]) -> Result<()> {
    if key.len() > MAX_KEY_LEN {
        return Err(Error::KeyTooLarge(key.len()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_what_is_over_the_limits_and_keeps_the_rest() {
        let mut batch = WriteBatch::new();
        batch.put("ok", "value").unwrap();
        assert!(matches!(
            batch.delete(vec![0; MAX_KEY_LEN + 1]),
            Err(Error::KeyTooLarge(_))
        ));
        assert!(matches!(
            batch.put("k", vec![0; MAX_VALUE_LEN + 1]),
            Err(Error::ValueTooLarge(_))
        ));
        assert_eq!(batch.len(), 1);
    }
}
