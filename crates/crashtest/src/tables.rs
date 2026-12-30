//! Whether a run reached the disk at all: a test whose writes never leave the
//! memtable passes without having tried flush or compaction.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;

/// Follows the table files of the store from one cycle to the next.
#[derive(Debug, Default)]
pub struct Tables {
    /// The tables there now, and in how many looks in a row each was found.
    present: BTreeMap<OsString, u32>,
    pub written: u64,
    /// Removed after having stayed for a whole cycle. A table seen only once may
    /// be one that a kill left unfinished and recovery deleted.
    pub replaced: u64,
}

impl Tables {
    pub fn observe(&mut self, dir: &Path) -> io::Result<()> {
        let mut now = BTreeMap::new();
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name();
            if Path::new(&name).extension().is_some_and(|e| e == "sst") {
                let looks = self.present.get(&name).copied().unwrap_or(0);
                self.written += u64::from(looks == 0);
                now.insert(name, looks + 1);
            }
        }
        self.replaced += self
            .present
            .iter()
            .filter(|&(name, &looks)| looks > 1 && !now.contains_key(name))
            .count() as u64;
        self.present = now;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_tables_written_and_tables_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let mut tables = Tables::default();
        for name in ["000001.sst", "000002.wal"] {
            std::fs::write(file(name), "").unwrap();
        }
        tables.observe(dir.path()).unwrap();
        tables.observe(dir.path()).unwrap();
        assert_eq!((tables.written, tables.replaced), (1, 0));

        std::fs::remove_file(file("000001.sst")).unwrap();
        std::fs::write(file("000003.sst"), "").unwrap();
        tables.observe(dir.path()).unwrap();
        assert_eq!((tables.written, tables.replaced), (2, 1));

        // Seen once and gone: not counted as replaced.
        std::fs::remove_file(file("000003.sst")).unwrap();
        tables.observe(dir.path()).unwrap();
        assert_eq!((tables.written, tables.replaced), (2, 1));
    }
}
