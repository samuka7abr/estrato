//! Sorted string tables: immutable files, sorted by key, one entry per key.
//! Format: docs/ARCHITECTURE.md.
//!
//! The sparse index, the last key of each block, and the bloom filter stay in
//! memory. A read that the filter lets through takes one block from the cache,
//! or from the file.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;

use crate::bloom::{Builder, Filter};
use crate::wal::{self, KIND_DELETE, KIND_PUT};
use crate::{BlockCache, Entry, Error, MAX_KEY_LEN, MAX_VALUE_LEN, Options, Result};

/// Last bytes of every table.
pub const MAGIC: [u8; 8] = *b"ESTRSST1";
const VERSION: u32 = 1;
const FOOTER_LEN: usize = 48;
const CRC_LEN: usize = 4;

/// How tables are written and read. One per engine: flush, recovery and
/// compaction all build their tables with it.
#[derive(Debug, Clone)]
pub struct TableOptions {
    /// A block closes when it passes this size.
    pub block_bytes: usize,
    /// 0 turns the bloom filter off.
    pub bloom_bits_per_key: u8,
    pub cache: Arc<BlockCache>,
}

impl From<&Options> for TableOptions {
    fn from(options: &Options) -> Self {
        Self {
            block_bytes: options.block_bytes,
            bloom_bits_per_key: options.bloom_bits_per_key,
            cache: Arc::new(BlockCache::new(options.block_cache_bytes)),
        }
    }
}

impl Default for TableOptions {
    fn default() -> Self {
        Self::from(&Options::default())
    }
}

/// A table open for reading.
#[derive(Debug)]
pub struct Table {
    path: PathBuf,
    file: File,
    index: Index,
    /// `None` if the table has none or the engine has it off.
    filter: Option<Filter>,
    cache: Arc<BlockCache>,
    /// What the cache knows this table by.
    id: u64,
    smallest: Box<[u8]>,
    bytes: u64,
    entries: u64,
}

/// Where each block is and the last key in it. The keys share one buffer: an
/// allocation per block would cost more than the key.
#[derive(Debug, Default)]
struct Index {
    keys: Vec<u8>,
    blocks: Vec<Block>,
}

/// Where a data block is in its table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Block {
    offset: u64,
    /// With its checksum.
    len: u32,
    /// Where the last key of the block ends in `Index::keys`.
    key_end: u32,
}

impl Index {
    fn push(&mut self, last_key: &[u8], offset: u64, len: u32) -> Option<()> {
        self.keys.extend_from_slice(last_key);
        let key_end = u32::try_from(self.keys.len()).ok()?;
        self.blocks.push(Block {
            offset,
            len,
            key_end,
        });
        Some(())
    }

    fn last_key(&self, block: usize) -> &[u8] {
        let start = match block {
            0 => 0,
            _ => self.blocks[block - 1].key_end,
        };
        &self.keys[start as usize..self.blocks[block].key_end as usize]
    }

    /// The position of the only block that can hold `key`.
    fn find(&self, key: &[u8]) -> Option<usize> {
        let (mut low, mut high) = (0, self.blocks.len());
        while low < high {
            let middle = low + (high - low) / 2;
            if self.last_key(middle) < key {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        (low < self.blocks.len()).then_some(low)
    }
}

impl Table {
    /// Opens a table and loads its index and its filter. Every offset is
    /// checked here, so that a damaged file is an error and never a wrong
    /// answer. With the filter off, the one in the file is left there.
    pub fn open(path: &Path, options: &TableOptions) -> Result<Self> {
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        let body = bytes
            .checked_sub(FOOTER_LEN as u64)
            .ok_or_else(|| corrupted(path, "shorter than a footer"))?;
        let mut footer = [0; FOOTER_LEN];
        file.read_exact_at(&mut footer, body)?;
        let footer = Footer::decode(&footer).ok_or_else(|| corrupted(path, "bad footer"))?;
        let index_end = footer.index_offset.checked_add(u64::from(footer.index_len));
        let filter_end = footer
            .filter_offset
            .checked_add(u64::from(footer.filter_len));
        if index_end != Some(body) || filter_end != Some(footer.index_offset) {
            return Err(corrupted(path, "sections do not add up to the file"));
        }

        let mut section = vec![0; footer.index_len as usize];
        file.read_exact_at(&mut section, footer.index_offset)?;
        let index = checked(&section)
            .and_then(|payload| decode_index(payload, footer.filter_offset))
            .ok_or_else(|| corrupted(path, "bad index"))?;

        let filter = if footer.filter_len > 0 && options.bloom_bits_per_key > 0 {
            let mut section = vec![0; footer.filter_len as usize];
            file.read_exact_at(&mut section, footer.filter_offset)?;
            let filter = checked(&section)
                .and_then(|payload| Filter::decode(payload, index.blocks.len()))
                .ok_or_else(|| corrupted(path, "bad filter"))?;
            Some(filter)
        } else {
            None
        };

        let mut table = Self {
            path: path.to_owned(),
            file,
            index,
            filter,
            id: options.cache.table_id(),
            cache: Arc::clone(&options.cache),
            smallest: Box::default(),
            bytes,
            entries: footer.entries,
        };
        // Past the cache, which is for what clients ask for.
        let first = table.read_payload(table.index.blocks[0])?;
        table.smallest = next_entry(&mut &first[..])
            .ok_or_else(|| corrupted(path, "bad block"))?
            .0
            .into();
        Ok(table)
    }

    /// What this table knows about `key`. `None` means nothing: look further
    /// down.
    pub fn get(&self, key: &[u8]) -> Result<Option<Entry>> {
        let Some(block) = self.candidate(key) else {
            return Ok(None);
        };
        let payload = match self.cached(block) {
            Some(payload) => payload,
            None => self.load(block)?,
        };
        self.search(&payload, key)
    }

    /// The only block that can hold `key`, or `None` if the key range, the
    /// index or the filter rules the table out. Reads nothing from disk.
    pub(crate) fn candidate(&self, key: &[u8]) -> Option<Block> {
        if key < self.smallest() {
            return None;
        }
        let position = self.index.find(key)?;
        if let Some(filter) = &self.filter
            && !filter.may_contain(position, key)
        {
            self.cache.bloom_negative();
            return None;
        }
        Some(self.index.blocks[position])
    }

    /// What the block that [`Table::candidate`] chose says about `key`.
    pub(crate) fn search(&self, payload: &[u8], key: &[u8]) -> Result<Option<Entry>> {
        let mut input = payload;
        while !input.is_empty() {
            let (found, value) =
                next_entry(&mut input).ok_or_else(|| corrupted(&self.path, "bad entry"))?;
            if found == key {
                // Copied: a slice would keep the whole block alive, outside
                // the budget of the cache once it is evicted.
                return Ok(Some(match value {
                    Some(value) => Entry::Value(Bytes::copy_from_slice(value)),
                    None => Entry::Tombstone,
                }));
            }
            if found > key {
                break;
            }
        }
        if self.filter.is_some() {
            self.cache.bloom_false_positive();
        }
        Ok(None)
    }

    /// The entries of a block, if the cache holds them.
    pub(crate) fn cached(&self, block: Block) -> Option<Bytes> {
        self.cache.get((self.id, block.offset))
    }

    /// The entries of a block, if the page cache holds all of it: the read
    /// never waits for the disk. `None` means that [`Table::load`] has to.
    pub(crate) fn resident(&self, block: Block) -> Result<Option<Bytes>> {
        let mut bytes = vec![0; block.len as usize];
        if !read_resident(&self.file, &mut bytes, block.offset) {
            return Ok(None);
        }
        let payload = self.verified(bytes)?;
        self.cache.insert((self.id, block.offset), payload.clone());
        Ok(Some(payload))
    }

    /// The entries of a block, from the file into the cache.
    pub(crate) fn load(&self, block: Block) -> Result<Bytes> {
        let payload = self.read_payload(block)?;
        self.cache.insert((self.id, block.offset), payload.clone());
        Ok(payload)
    }

    /// The entries of a block from the file, after its checksum is verified.
    fn read_payload(&self, block: Block) -> Result<Bytes> {
        let mut bytes = vec![0; block.len as usize];
        self.file.read_exact_at(&mut bytes, block.offset)?;
        self.verified(bytes)
    }

    /// Every entry in key order, tombstones included, for compaction. It reads
    /// the file and not the cache, which stays with what clients ask for.
    /// Keys and values are slices of their block, so drop them as you go.
    pub fn iter(&self) -> TableIter<'_> {
        TableIter {
            table: self,
            next_block: 0,
            block: Bytes::new(),
        }
    }

    /// The payload of a block read with its checksum, once that is verified.
    fn verified(&self, mut bytes: Vec<u8>) -> Result<Bytes> {
        if checked(&bytes).is_none() {
            return Err(corrupted(&self.path, "block with a bad checksum"));
        }
        bytes.truncate(bytes.len() - CRC_LEN);
        Ok(bytes.into())
    }

    pub fn smallest(&self) -> &[u8] {
        &self.smallest
    }

    pub fn largest(&self) -> &[u8] {
        self.index.last_key(self.index.blocks.len() - 1)
    }

    /// Size of the file.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Keys in the table, tombstones included.
    pub fn entries(&self) -> u64 {
        self.entries
    }
}

/// See [`Table::iter`]. It ends after the first error.
#[derive(Debug)]
pub struct TableIter<'a> {
    table: &'a Table,
    next_block: usize,
    /// What is left of the current block, without its checksum.
    block: Bytes,
}

impl TableIter<'_> {
    fn entry(&mut self) -> Result<(Bytes, Entry)> {
        if self.block.is_empty() {
            self.block = self
                .table
                .read_payload(self.table.index.blocks[self.next_block])?;
            self.next_block += 1;
        }
        let mut input = &self.block[..];
        let (key, value) =
            next_entry(&mut input).ok_or_else(|| corrupted(&self.table.path, "bad entry"))?;
        let key = self.block.slice_ref(key);
        let entry = match value {
            Some(value) => Entry::Value(self.block.slice_ref(value)),
            None => Entry::Tombstone,
        };
        let used = self.block.len() - input.len();
        let _ = self.block.split_to(used);
        Ok((key, entry))
    }
}

impl Iterator for TableIter<'_> {
    type Item = Result<(Bytes, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.block.is_empty() && self.next_block == self.table.index.blocks.len() {
            return None;
        }
        let entry = self.entry();
        if entry.is_err() {
            self.block.clear();
            self.next_block = self.table.index.blocks.len();
        }
        Some(entry)
    }
}

/// Writes a table. Keys must be added in ascending order, and at least one.
#[derive(Debug)]
pub struct TableWriter {
    path: PathBuf,
    file: BufWriter<File>,
    block_bytes: usize,
    block: Vec<u8>,
    smallest: Vec<u8>,
    last_key: Vec<u8>,
    index: Index,
    filter: Option<Builder>,
    cache: Arc<BlockCache>,
    offset: u64,
    entries: u64,
}

impl TableWriter {
    pub fn create(path: &Path, options: &TableOptions) -> Result<Self> {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        Ok(Self {
            path: path.to_owned(),
            file: BufWriter::with_capacity(256 << 10, file),
            block_bytes: options.block_bytes,
            block: Vec::new(),
            smallest: Vec::new(),
            last_key: Vec::new(),
            index: Index::default(),
            filter: Builder::new(options.bloom_bits_per_key),
            cache: Arc::clone(&options.cache),
            offset: 0,
            entries: 0,
        })
    }

    pub fn add(&mut self, key: &[u8], entry: &Entry) -> Result<()> {
        debug_assert!(self.entries == 0 || key > &self.last_key[..]);
        // `WriteBatch` has checked both lengths, so the casts keep every bit.
        self.block
            .extend_from_slice(&(key.len() as u16).to_le_bytes());
        self.block.extend_from_slice(key);
        let (kind, value) = match entry {
            Entry::Value(value) => (KIND_PUT, &value[..]),
            Entry::Tombstone => (KIND_DELETE, &[][..]),
        };
        self.block.push(kind);
        self.block
            .extend_from_slice(&(value.len() as u32).to_le_bytes());
        self.block.extend_from_slice(value);
        if self.entries == 0 {
            self.smallest.extend_from_slice(key);
        }
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        self.entries += 1;
        if let Some(filter) = &mut self.filter {
            filter.add(key);
        }
        if self.block.len() >= self.block_bytes {
            self.close_block()?;
        }
        Ok(())
    }

    fn close_block(&mut self) -> Result<()> {
        let len = write_section(&mut self.file, &mut self.block)?;
        self.index
            .push(&self.last_key, self.offset, len)
            .ok_or(Error::InvalidOption("table too large for its index"))?;
        self.offset += u64::from(len);
        self.block.clear();
        if let Some(filter) = &mut self.filter {
            filter.block_closed(self.index.blocks.len() as u32);
        }
        Ok(())
    }

    /// Writes index and footer, syncs file and directory and returns the table
    /// open for reading.
    pub fn finish(mut self) -> Result<Table> {
        if !self.block.is_empty() {
            self.close_block()?;
        }
        if self.index.blocks.is_empty() {
            return Err(Error::InvalidOption("a table needs at least one entry"));
        }

        let filter = self
            .filter
            .take()
            .map(|filter| filter.finish(self.index.blocks.len() as u32));
        let filter_len = match &filter {
            Some(filter) => write_section(&mut self.file, &mut filter.encode())?,
            None => 0,
        };
        let index_offset = self.offset + u64::from(filter_len);

        let mut section = Vec::new();
        for (number, block) in self.index.blocks.iter().enumerate() {
            let key = self.index.last_key(number);
            section.extend_from_slice(&(key.len() as u16).to_le_bytes());
            section.extend_from_slice(key);
            section.extend_from_slice(&block.offset.to_le_bytes());
            section.extend_from_slice(&block.len.to_le_bytes());
        }
        let index_len = write_section(&mut self.file, &mut section)?;
        let footer = Footer {
            index_offset,
            index_len,
            filter_offset: self.offset,
            filter_len,
            entries: self.entries,
        };
        self.file.write_all(&footer.encode())?;
        let file = self.file.into_inner().map_err(|error| error.into_error())?;
        file.sync_all()?;
        wal::sync_parent(&self.path)?;

        self.index.keys.shrink_to_fit();
        self.index.blocks.shrink_to_fit();
        Ok(Table {
            file: File::open(&self.path)?,
            bytes: index_offset + u64::from(index_len) + FOOTER_LEN as u64,
            path: self.path,
            index: self.index,
            filter,
            id: self.cache.table_id(),
            cache: self.cache,
            smallest: self.smallest.into(),
            entries: self.entries,
        })
    }
}

/// Fills `bytes` from `offset` with what is already in memory. False if any of
/// it would have to come from the disk, or the filesystem cannot tell.
#[cfg(target_os = "linux")]
fn read_resident(file: &File, bytes: &mut [u8], offset: u64) -> bool {
    use rustix::io::{ReadWriteFlags, preadv2};
    let len = bytes.len();
    let buffers = &mut [std::io::IoSliceMut::new(bytes)];
    // Any error, and a short read, leave the block to the blocking read, which
    // reports what is wrong if something is.
    preadv2(file, buffers, offset, ReadWriteFlags::NOWAIT).is_ok_and(|read| read == len)
}

#[cfg(not(target_os = "linux"))]
fn read_resident(_: &File, _: &mut [u8], _: u64) -> bool {
    false
}

/// Appends the checksum to `section` and writes both. Returns the length.
fn write_section(file: &mut impl Write, section: &mut Vec<u8>) -> Result<u32> {
    let crc = crc32c::crc32c(section);
    section.extend_from_slice(&crc.to_le_bytes());
    let len = u32::try_from(section.len())
        .map_err(|_| Error::InvalidOption("table section too large"))?;
    file.write_all(section)?;
    Ok(len)
}

/// The payload of a section, if its checksum is right.
fn checked(section: &[u8]) -> Option<&[u8]> {
    let (payload, crc) = section.split_last_chunk::<CRC_LEN>()?;
    (crc32c::crc32c(payload) == u32::from_le_bytes(*crc)).then_some(payload)
}

/// Key and value of the next entry of a block, `None` for a deleted key.
fn next_entry<'a>(input: &mut &'a [u8]) -> Option<(&'a [u8], Option<&'a [u8]>)> {
    let key_len = usize::from(u16::from_le_bytes(wal::take_array(input)?));
    if key_len > MAX_KEY_LEN {
        return None;
    }
    let key = wal::take(input, key_len)?;
    let [kind] = wal::take_array(input)?;
    let value_len = u32::from_le_bytes(wal::take_array(input)?) as usize;
    if value_len > MAX_VALUE_LEN {
        return None;
    }
    let value = wal::take(input, value_len)?;
    match kind {
        KIND_PUT => Some((key, Some(value))),
        KIND_DELETE if value.is_empty() => Some((key, None)),
        _ => None,
    }
}

/// `None` unless the blocks cover `0..data_end` with ascending last keys.
fn decode_index(mut input: &[u8], data_end: u64) -> Option<Index> {
    let mut index = Index::default();
    let mut end = 0;
    while !input.is_empty() {
        let key_len = usize::from(u16::from_le_bytes(wal::take_array(&mut input)?));
        if key_len > MAX_KEY_LEN {
            return None;
        }
        let key = wal::take(&mut input, key_len)?;
        let offset = u64::from_le_bytes(wal::take_array(&mut input)?);
        let len = u32::from_le_bytes(wal::take_array(&mut input)?);
        let ascending = index.blocks.is_empty() || index.last_key(index.blocks.len() - 1) < key;
        if offset != end || (len as usize) <= CRC_LEN || !ascending {
            return None;
        }
        end = offset.checked_add(u64::from(len))?;
        if end > data_end {
            return None;
        }
        index.push(key, offset, len)?;
    }
    index.keys.shrink_to_fit();
    index.blocks.shrink_to_fit();
    (end == data_end && !index.blocks.is_empty()).then_some(index)
}

struct Footer {
    index_offset: u64,
    index_len: u32,
    filter_offset: u64,
    filter_len: u32,
    entries: u64,
}

impl Footer {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(FOOTER_LEN);
        bytes.extend_from_slice(&self.index_offset.to_le_bytes());
        bytes.extend_from_slice(&self.index_len.to_le_bytes());
        bytes.extend_from_slice(&self.filter_offset.to_le_bytes());
        bytes.extend_from_slice(&self.filter_len.to_le_bytes());
        bytes.extend_from_slice(&self.entries.to_le_bytes());
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        let crc = crc32c::crc32c(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes.extend_from_slice(&MAGIC);
        bytes
    }

    fn decode(footer: &[u8; FOOTER_LEN]) -> Option<Self> {
        let fields = checked(footer.strip_suffix(&MAGIC)?)?;
        let input = &mut &fields[..];
        let decoded = Self {
            index_offset: u64::from_le_bytes(wal::take_array(input)?),
            index_len: u32::from_le_bytes(wal::take_array(input)?),
            filter_offset: u64::from_le_bytes(wal::take_array(input)?),
            filter_len: u32::from_le_bytes(wal::take_array(input)?),
            entries: u64::from_le_bytes(wal::take_array(input)?),
        };
        (u32::from_le_bytes(wal::take_array(input)?) == VERSION).then_some(decoded)
    }
}

fn corrupted(path: &Path, reason: &'static str) -> Error {
    Error::Corrupted {
        path: path.to_owned(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(i: u32) -> Entry {
        match i % 7 {
            0 => Entry::Tombstone,
            // Larger than a block.
            1 => Entry::Value(vec![1; 500].into()),
            _ => Entry::Value(format!("value {i}").into()),
        }
    }

    fn key(i: u32) -> Vec<u8> {
        format!("key{i:05}").into_bytes()
    }

    fn options() -> TableOptions {
        TableOptions {
            block_bytes: 128,
            ..TableOptions::default()
        }
    }

    fn write(path: &Path, count: u32) -> Table {
        let mut writer = TableWriter::create(path, &options()).unwrap();
        // Even numbers only, to have keys that are missing in between.
        for i in 0..count {
            writer.add(&key(2 * i), &entry(i)).unwrap();
        }
        writer.finish().unwrap()
    }

    #[test]
    fn what_was_written_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sst");
        let written = write(&path, 200);
        let opened = Table::open(&path, &options()).unwrap();

        for table in [written, opened] {
            assert_eq!(table.smallest(), key(0));
            assert_eq!(table.largest(), key(398));
            assert_eq!(table.entries(), 200);
            assert_eq!(table.bytes(), std::fs::metadata(&path).unwrap().len());
            for i in 0..200 {
                assert_eq!(table.get(&key(2 * i)).unwrap(), Some(entry(i)), "{i}");
                assert_eq!(table.get(&key(2 * i + 1)).unwrap(), None, "{i}");
            }
            assert_eq!(table.get(b"a").unwrap(), None);
            assert_eq!(table.get(b"z").unwrap(), None);
        }
    }

    #[test]
    fn iter_yields_every_entry_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let table = write(&dir.path().join("t.sst"), 200);
        let entries: Vec<_> = table.iter().map(Result::unwrap).collect();
        let expected: Vec<_> = (0..200)
            .map(|i| (Bytes::from(key(2 * i)), entry(i)))
            .collect();
        assert_eq!(entries, expected);
    }

    #[test]
    fn iter_ends_at_the_first_damaged_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sst");
        let table = write(&path, 200);
        let mut bytes = std::fs::read(&path).unwrap();
        let second = table.index.blocks[1].offset as usize;
        bytes[second] ^= 1;
        std::fs::write(&path, bytes).unwrap();

        let mut entries = table.iter().skip_while(Result::is_ok);
        assert!(matches!(entries.next(), Some(Err(Error::Corrupted { .. }))));
        assert!(entries.next().is_none());
    }

    #[test]
    fn any_damaged_byte_or_cut_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sst");
        write(&path, 20);
        let good = std::fs::read(&path).unwrap();
        let read_all = || -> Result<()> {
            let table = Table::open(&path, &options())?;
            for i in 0..20 {
                assert_eq!(table.get(&key(2 * i))?, Some(entry(i)));
            }
            Ok(())
        };
        read_all().unwrap();

        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            std::fs::write(&path, bad).unwrap();
            assert!(matches!(read_all(), Err(Error::Corrupted { .. })), "{at}");
        }
        for len in 0..good.len() {
            std::fs::write(&path, &good[..len]).unwrap();
            assert!(read_all().is_err(), "{len}");
        }
    }
}
