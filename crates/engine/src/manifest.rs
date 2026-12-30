//! The list of live tables. It is replaced whole: written aside, synced and
//! renamed over the old one, so a crash leaves one list or the other.
//! Format: docs/ARCHITECTURE.md.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use crate::sstable::Table;
use crate::wal::{self, take, take_array};
use crate::{Error, Result};

const MAGIC: [u8; 8] = *b"ESTRMAN1";
pub(crate) const FILE: &str = "MANIFEST";
pub(crate) const TEMPORARY: &str = "MANIFEST.tmp";

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Manifest {
    /// No file of the store has this number or a higher one.
    pub(crate) next_file: u64,
    /// Logs with a lower number are already in the tables.
    pub(crate) oldest_wal: u64,
    /// Newest first, which is the order reads search them in.
    pub(crate) tables: Vec<TableMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableMeta {
    pub(crate) number: u64,
    pub(crate) bytes: u64,
    pub(crate) entries: u64,
    pub(crate) smallest: Vec<u8>,
    pub(crate) largest: Vec<u8>,
}

impl TableMeta {
    pub(crate) fn of(number: u64, table: &Table) -> Self {
        Self {
            number,
            bytes: table.bytes(),
            entries: table.entries(),
            smallest: table.smallest().to_vec(),
            largest: table.largest().to_vec(),
        }
    }
}

impl Manifest {
    /// `None` if the directory has no manifest.
    pub(crate) fn load(dir: &Path) -> Result<Option<Self>> {
        let path = dir.join(FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        match Self::decode(&bytes) {
            Some(manifest) => Ok(Some(manifest)),
            None => Err(Error::Corrupted {
                path,
                reason: "bad manifest",
            }),
        }
    }

    /// Durable when it returns.
    pub(crate) fn store(&self, dir: &Path) -> Result<()> {
        let temporary = dir.join(TEMPORARY);
        let mut file = File::create(&temporary)?;
        file.write_all(&self.encode())?;
        file.sync_all()?;
        let path = dir.join(FILE);
        fs::rename(temporary, &path)?;
        wal::sync_parent(&path)?;
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&self.next_file.to_le_bytes());
        bytes.extend_from_slice(&self.oldest_wal.to_le_bytes());
        bytes.extend_from_slice(&(self.tables.len() as u32).to_le_bytes());
        for table in &self.tables {
            bytes.extend_from_slice(&table.number.to_le_bytes());
            bytes.extend_from_slice(&table.bytes.to_le_bytes());
            bytes.extend_from_slice(&table.entries.to_le_bytes());
            for key in [&table.smallest, &table.largest] {
                bytes.extend_from_slice(&(key.len() as u16).to_le_bytes());
                bytes.extend_from_slice(key);
            }
        }
        let crc = crc32c::crc32c(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (payload, crc) = bytes.split_last_chunk::<4>()?;
        if crc32c::crc32c(payload) != u32::from_le_bytes(*crc) {
            return None;
        }
        let input = &mut payload.strip_prefix(&MAGIC)?;
        let next_file = u64::from_le_bytes(take_array(input)?);
        let oldest_wal = u64::from_le_bytes(take_array(input)?);
        let count = u32::from_le_bytes(take_array(input)?);
        let mut tables = Vec::new();
        for _ in 0..count {
            let number = u64::from_le_bytes(take_array(input)?);
            let bytes = u64::from_le_bytes(take_array(input)?);
            let entries = u64::from_le_bytes(take_array(input)?);
            let mut key = || {
                let len = usize::from(u16::from_le_bytes(take_array(input)?));
                Some(take(input, len)?.to_vec())
            };
            tables.push(TableMeta {
                number,
                bytes,
                entries,
                smallest: key()?,
                largest: key()?,
            });
        }
        input.is_empty().then_some(Self {
            next_file,
            oldest_wal,
            tables,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_stored_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Manifest::load(dir.path()).unwrap(), None);
        let manifest = Manifest {
            next_file: 9,
            oldest_wal: 7,
            tables: vec![TableMeta {
                number: 3,
                bytes: 100,
                entries: 2,
                smallest: b"a".to_vec(),
                largest: Vec::new(),
            }],
        };
        manifest.store(dir.path()).unwrap();
        assert_eq!(Manifest::load(dir.path()).unwrap(), Some(manifest));
        assert!(!dir.path().join(TEMPORARY).exists());
    }
}
