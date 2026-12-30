//! Sorted string tables: immutable files, sorted by key, one entry per key.
//! Format: docs/ARCHITECTURE.md.
//!
//! The index has two levels. The top one, the last key of each partition, stays
//! in memory. A partition lists a run of data blocks and carries the bloom
//! filter of their keys; partitions are kept in memory while the budget of
//! [`TableMemory`] has room, and past it they come through the block cache like
//! data blocks. A read that the filter lets through takes one data block.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;

use crate::bloom::{self, Builder};
use crate::wal::{self, KIND_DELETE, KIND_PUT};
use crate::{BlockCache, Entry, Error, MAX_KEY_LEN, MAX_VALUE_LEN, Options, Result};

/// Last bytes of every table.
pub const MAGIC: [u8; 8] = *b"ESTRSST1";
const VERSION: u32 = 2;
const FOOTER_LEN: usize = 36;
const CRC_LEN: usize = 4;
/// A partition closes once its entries pass this and it lists enough blocks.
const PARTITION_BYTES: usize = 4 << 10;
/// Fewer blocks than this per partition would make the top level, which always
/// stays in memory, nearly as large as the index.
const PARTITION_BLOCKS: usize = 16;

/// How tables are written and read. One per engine: flush, recovery and
/// compaction all build their tables with it.
#[derive(Debug, Clone)]
pub struct TableOptions {
    /// A block closes when it passes this size.
    pub block_bytes: usize,
    /// 0 turns the bloom filter off.
    pub bloom_bits_per_key: u8,
    pub cache: Arc<BlockCache>,
    pub memory: Arc<TableMemory>,
}

impl From<&Options> for TableOptions {
    fn from(options: &Options) -> Self {
        Self {
            block_bytes: options.block_bytes,
            bloom_bits_per_key: options.bloom_bits_per_key,
            cache: Arc::new(BlockCache::new(options.block_cache_bytes)),
            memory: Arc::new(TableMemory::new(options.table_memory_bytes)),
        }
    }
}

impl Default for TableOptions {
    fn default() -> Self {
        Self::from(&Options::default())
    }
}

/// The memory that the indexes and filters of all the tables of an engine may
/// hold between them.
#[derive(Debug)]
pub struct TableMemory {
    capacity: usize,
    used: AtomicUsize,
}

impl TableMemory {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            used: AtomicUsize::new(0),
        }
    }

    /// Bytes held now.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Takes `bytes` if they fit under the cap.
    fn reserve(&self, bytes: usize) -> bool {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|&total| total <= self.capacity)
            })
            .is_ok()
    }
}

/// A table open for reading.
#[derive(Debug)]
pub struct Table {
    path: PathBuf,
    file: File,
    /// The partitions, by their last key.
    top: Index,
    /// The partitions that are kept in memory, filled as they are used.
    pinned: Box<[OnceLock<Bytes>]>,
    /// What this table holds of `memory`.
    reserved: AtomicUsize,
    memory: Arc<TableMemory>,
    /// Whether the filters of the partitions are consulted.
    filtered: bool,
    cache: Arc<BlockCache>,
    /// What the cache knows this table by.
    id: u64,
    smallest: Box<[u8]>,
    bytes: u64,
    entries: u64,
}

/// Where each partition is and the last key in it. The keys share one buffer:
/// an allocation per partition would cost more than the key.
#[derive(Debug, Default)]
struct Index {
    keys: Vec<u8>,
    blocks: Vec<Block>,
}

/// Where a block is in its table.
#[derive(Debug, Clone, Copy)]
struct Block {
    offset: u64,
    /// With its checksum.
    len: u32,
    /// Where its last key ends in `Index::keys`.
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

    /// The position of the only partition that can hold `key`.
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

    /// What the index costs in memory.
    fn memory(&self) -> usize {
        self.keys.len() + self.blocks.len() * size_of::<Block>()
    }
}

/// A partition read from its bytes: a filter, the entries of the data blocks
/// and where each entry starts.
struct Partition<'a> {
    filter: &'a [u8],
    entries: &'a [u8],
    /// One `u32` for each entry.
    starts: &'a [u8],
}

/// A data block as a partition lists it.
struct Listed<'a> {
    last_key: &'a [u8],
    offset: u64,
    len: u32,
}

impl<'a> Partition<'a> {
    fn parse(payload: &'a [u8]) -> Option<Self> {
        let (rest, count) = payload.split_last_chunk::<4>()?;
        let starts_len = (u32::from_le_bytes(*count) as usize).checked_mul(4)?;
        let mut input = rest;
        let filter_len = u32::from_le_bytes(wal::take_array(&mut input)?) as usize;
        let filter = wal::take(&mut input, filter_len)?;
        let entries_len = input.len().checked_sub(starts_len)?;
        let (entries, starts) = input.split_at(entries_len);
        (starts_len > 0).then_some(Self {
            filter,
            entries,
            starts,
        })
    }

    fn len(&self) -> usize {
        self.starts.len() / 4
    }

    fn entry(&self, number: usize) -> Option<Listed<'a>> {
        let start = self.starts.get(4 * number..4 * number + 4)?;
        let start = u32::from_le_bytes(start.try_into().ok()?) as usize;
        let mut input = self.entries.get(start..)?;
        let key_len = usize::from(u16::from_le_bytes(wal::take_array(&mut input)?));
        if key_len > MAX_KEY_LEN {
            return None;
        }
        Some(Listed {
            last_key: wal::take(&mut input, key_len)?,
            offset: u64::from_le_bytes(wal::take_array(&mut input)?),
            len: u32::from_le_bytes(wal::take_array(&mut input)?),
        })
    }

    /// The first data block whose last key is not below `key`.
    fn find(&self, key: &[u8]) -> Option<Option<Listed<'a>>> {
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let middle = low + (high - low) / 2;
            if self.entry(middle)?.last_key < key {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        match low < self.len() {
            true => self.entry(low).map(Some),
            false => Some(None),
        }
    }
}

/// What [`Table::lookup`] could do.
pub(crate) enum Lookup {
    Found(Option<Entry>),
    /// Something has to come from the disk, and the caller would not wait.
    OnDisk,
}

impl Table {
    /// Opens a table and loads the top level of its index. Every offset is
    /// checked before it is used, so that a damaged file is an error and never
    /// a wrong answer. With the filter off, the ones in the file are ignored.
    pub fn open(path: &Path, options: &TableOptions) -> Result<Self> {
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        let body = bytes
            .checked_sub(FOOTER_LEN as u64)
            .ok_or_else(|| corrupted(path, "shorter than a footer"))?;
        let mut footer = [0; FOOTER_LEN];
        file.read_exact_at(&mut footer, body)?;
        let footer = Footer::decode(&footer).ok_or_else(|| corrupted(path, "bad footer"))?;
        if footer.index_offset.checked_add(u64::from(footer.index_len)) != Some(body) {
            return Err(corrupted(path, "sections do not add up to the file"));
        }

        let mut section = vec![0; footer.index_len as usize];
        file.read_exact_at(&mut section, footer.index_offset)?;
        let top = checked(&section)
            .and_then(|payload| decode_top(payload, footer.index_offset))
            .ok_or_else(|| corrupted(path, "bad index"))?;

        let mut table = Self::assemble(path.to_owned(), file, top, options);
        table.bytes = bytes;
        table.entries = footer.entries;
        // Past the cache and the pins, which are for what clients ask for.
        let first = table.read_payload(table.top.blocks[0])?;
        let first = Partition::parse(&first)
            .and_then(|partition| partition.entry(0))
            .ok_or_else(|| corrupted(path, "bad index partition"))?;
        let first = table.read_payload(table.data_block(0, &first)?)?;
        table.smallest = next_entry(&mut &first[..])
            .ok_or_else(|| corrupted(path, "bad block"))?
            .0
            .into();
        Ok(table)
    }

    /// A table with nothing pinned yet. The top of its index is charged to the
    /// memory budget even past the cap: there is no reading without it.
    fn assemble(path: PathBuf, file: File, top: Index, options: &TableOptions) -> Self {
        let reserved = top.memory();
        options.memory.used.fetch_add(reserved, Ordering::Relaxed);
        Self {
            path,
            file,
            pinned: top.blocks.iter().map(|_| OnceLock::new()).collect(),
            top,
            reserved: AtomicUsize::new(reserved),
            memory: Arc::clone(&options.memory),
            filtered: options.bloom_bits_per_key > 0,
            id: options.cache.table_id(),
            cache: Arc::clone(&options.cache),
            smallest: Box::default(),
            bytes: 0,
            entries: 0,
        }
    }

    /// What this table knows about `key`. `None` means nothing: look further
    /// down.
    pub fn get(&self, key: &[u8]) -> Result<Option<Entry>> {
        match self.lookup(key, true)? {
            Lookup::Found(entry) => Ok(entry),
            // Only without waiting.
            Lookup::OnDisk => Err(corrupted(&self.path, "read did not finish")),
        }
    }

    /// [`Table::get`], which without `wait` gives up where it would have to
    /// read the disk.
    pub(crate) fn lookup(&self, key: &[u8], wait: bool) -> Result<Lookup> {
        if key < self.smallest() {
            return Ok(Lookup::Found(None));
        }
        let Some(number) = self.top.find(key) else {
            return Ok(Lookup::Found(None));
        };
        let Some(payload) = self.partition(number, wait)? else {
            return Ok(Lookup::OnDisk);
        };
        let bad = || corrupted(&self.path, "bad index partition");
        let partition = Partition::parse(&payload).ok_or_else(bad)?;
        let filtered = self.filtered && !partition.filter.is_empty();
        if filtered && !bloom::may_contain(partition.filter, key).ok_or_else(bad)? {
            self.cache.bloom_negative();
            return Ok(Lookup::Found(None));
        }
        let Some(listed) = partition.find(key).ok_or_else(bad)? else {
            return Ok(Lookup::Found(None));
        };
        let block = self.data_block(number, &listed)?;
        let Some(payload) = self.cached_block(block, wait)? else {
            return Ok(Lookup::OnDisk);
        };

        let mut input = &payload[..];
        while !input.is_empty() {
            let (found, value) =
                next_entry(&mut input).ok_or_else(|| corrupted(&self.path, "bad entry"))?;
            if found == key {
                // Copied: a slice would keep the whole block alive, outside
                // the budget of the cache once it is evicted.
                return Ok(Lookup::Found(Some(match value {
                    Some(value) => Entry::Value(Bytes::copy_from_slice(value)),
                    None => Entry::Tombstone,
                })));
            }
            if found > key {
                break;
            }
        }
        if filtered {
            self.cache.bloom_false_positive();
        }
        Ok(Lookup::Found(None))
    }

    /// The data block that a partition lists, if it is where one can be:
    /// between the partition before and this one.
    fn data_block(&self, number: usize, listed: &Listed) -> Result<Block> {
        let start = match number {
            0 => 0,
            _ => {
                let before = self.top.blocks[number - 1];
                before.offset + u64::from(before.len)
            }
        };
        let end = listed.offset.checked_add(u64::from(listed.len));
        if listed.offset < start
            || listed.len as usize <= CRC_LEN
            || end.is_none_or(|end| end > self.top.blocks[number].offset)
        {
            return Err(corrupted(&self.path, "block outside its partition"));
        }
        Ok(Block {
            offset: listed.offset,
            len: listed.len,
            key_end: 0,
        })
    }

    /// A partition, from memory, or else from the file. It stays pinned if the
    /// budget has room for it, and in the block cache otherwise.
    fn partition(&self, number: usize, wait: bool) -> Result<Option<Bytes>> {
        if let Some(payload) = self.pinned[number].get() {
            return Ok(Some(payload.clone()));
        }
        let block = self.top.blocks[number];
        let id = (self.id, block.offset);
        let cached = self.cache.get_partition(id);
        let found = cached.is_some();
        let payload = match cached {
            Some(payload) => payload,
            None => match self.fetch(block, wait)? {
                Some(payload) => payload,
                None => return Ok(None),
            },
        };
        if !self.pin(number, &payload) && !found {
            self.cache.insert(id, payload.clone());
        }
        Ok(Some(payload))
    }

    /// Keeps a partition in memory, if the budget has room.
    fn pin(&self, number: usize, payload: &Bytes) -> bool {
        let bytes = payload.len();
        if !self.memory.reserve(bytes) {
            return false;
        }
        // Another reader may have pinned it first.
        if self.pinned[number].set(payload.clone()).is_ok() {
            self.reserved.fetch_add(bytes, Ordering::Relaxed);
        } else {
            self.memory.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        true
    }

    /// The entries of a data block, from the cache or from the file.
    fn cached_block(&self, block: Block, wait: bool) -> Result<Option<Bytes>> {
        let id = (self.id, block.offset);
        if let Some(payload) = self.cache.get(id) {
            return Ok(Some(payload));
        }
        let Some(payload) = self.fetch(block, wait)? else {
            return Ok(None);
        };
        self.cache.miss();
        self.cache.insert(id, payload.clone());
        Ok(Some(payload))
    }

    /// A block from the file. Without `wait`, only if the page cache holds all
    /// of it.
    fn fetch(&self, block: Block, wait: bool) -> Result<Option<Bytes>> {
        if wait {
            return self.read_payload(block).map(Some);
        }
        let mut bytes = vec![0; block.len as usize];
        if !read_resident(&self.file, &mut bytes, block.offset) {
            return Ok(None);
        }
        self.verified(bytes).map(Some)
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
            next_partition: 0,
            partition: Bytes::new(),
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
        self.top.last_key(self.top.blocks.len() - 1)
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

impl Drop for Table {
    fn drop(&mut self) {
        let reserved = *self.reserved.get_mut();
        self.memory.used.fetch_sub(reserved, Ordering::Relaxed);
    }
}

/// See [`Table::iter`]. It ends after the first error.
#[derive(Debug)]
pub struct TableIter<'a> {
    table: &'a Table,
    next_partition: usize,
    /// The partition before `next_partition`, empty before the first one.
    partition: Bytes,
    /// The data block of `partition` to read next.
    next_block: usize,
    /// What is left of the current block, without its checksum.
    block: Bytes,
}

impl TableIter<'_> {
    /// Reads the next data block. `false` when there is none.
    fn advance(&mut self) -> Result<bool> {
        let table = self.table;
        let bad = || corrupted(&table.path, "bad index partition");
        let listed = match self.partition.is_empty() {
            true => 0,
            false => Partition::parse(&self.partition).ok_or_else(bad)?.len(),
        };
        if self.next_block == listed {
            if self.next_partition == table.top.blocks.len() {
                return Ok(false);
            }
            self.partition = match table.pinned[self.next_partition].get() {
                Some(payload) => payload.clone(),
                None => table.read_payload(table.top.blocks[self.next_partition])?,
            };
            self.next_partition += 1;
            self.next_block = 0;
        }
        let listed = Partition::parse(&self.partition)
            .and_then(|partition| partition.entry(self.next_block))
            .ok_or_else(bad)?;
        let block = table.data_block(self.next_partition - 1, &listed)?;
        self.block = table.read_payload(block)?;
        self.next_block += 1;
        Ok(true)
    }

    fn entry(&mut self) -> Result<(Bytes, Entry)> {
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

    /// Nothing more comes out.
    fn end(&mut self) {
        self.block.clear();
        self.partition.clear();
        self.next_block = 0;
        self.next_partition = self.table.top.blocks.len();
    }
}

impl Iterator for TableIter<'_> {
    type Item = Result<(Bytes, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.block.is_empty() {
            match self.advance() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(error) => {
                    self.end();
                    return Some(Err(error));
                }
            }
        }
        let entry = self.entry();
        if entry.is_err() {
            self.end();
        }
        Some(entry)
    }
}

/// Writes a table. Keys must be added in ascending order, and at least one.
/// It holds one block and one partition at a time, whatever the size of the
/// table.
#[derive(Debug)]
pub struct TableWriter {
    path: PathBuf,
    file: BufWriter<File>,
    options: TableOptions,
    block: Vec<u8>,
    smallest: Vec<u8>,
    last_key: Vec<u8>,
    /// The entries of the partition being filled, and where each starts.
    listed: Vec<u8>,
    starts: Vec<u8>,
    filter: Option<Builder>,
    top: Index,
    /// The partitions that the budget had room for, by their number.
    pins: Vec<(usize, Bytes)>,
    offset: u64,
    entries: u64,
}

impl TableWriter {
    pub fn create(path: &Path, options: &TableOptions) -> Result<Self> {
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        Ok(Self {
            path: path.to_owned(),
            file: BufWriter::with_capacity(256 << 10, file),
            options: options.clone(),
            block: Vec::new(),
            smallest: Vec::new(),
            last_key: Vec::new(),
            listed: Vec::new(),
            starts: Vec::new(),
            filter: Builder::new(options.bloom_bits_per_key),
            top: Index::default(),
            pins: Vec::new(),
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
        if self.block.len() >= self.options.block_bytes {
            self.close_block()?;
            if self.listed.len() >= PARTITION_BYTES && self.starts.len() / 4 >= PARTITION_BLOCKS {
                self.close_partition()?;
            }
        }
        Ok(())
    }

    fn close_block(&mut self) -> Result<()> {
        let len = write_section(&mut self.file, &mut self.block)?;
        let start = u32::try_from(self.listed.len()).map_err(|_| too_large())?;
        self.starts.extend_from_slice(&start.to_le_bytes());
        self.listed
            .extend_from_slice(&(self.last_key.len() as u16).to_le_bytes());
        self.listed.extend_from_slice(&self.last_key);
        self.listed.extend_from_slice(&self.offset.to_le_bytes());
        self.listed.extend_from_slice(&len.to_le_bytes());
        self.offset += u64::from(len);
        self.block.clear();
        Ok(())
    }

    fn close_partition(&mut self) -> Result<()> {
        let mut section = vec![0; 4];
        if let Some(filter) = &mut self.filter {
            filter.finish(&mut section);
        }
        let filter_len = u32::try_from(section.len() - 4).map_err(|_| too_large())?;
        section[..4].copy_from_slice(&filter_len.to_le_bytes());
        section.extend_from_slice(&self.listed);
        section.extend_from_slice(&self.starts);
        section.extend_from_slice(&((self.starts.len() / 4) as u32).to_le_bytes());

        let len = write_section(&mut self.file, &mut section)?;
        section.truncate(section.len() - CRC_LEN);
        if self.options.memory.reserve(section.len()) {
            section.shrink_to_fit();
            self.pins.push((self.top.blocks.len(), section.into()));
        }
        self.top
            .push(&self.last_key, self.offset, len)
            .ok_or_else(too_large)?;
        self.offset += u64::from(len);
        self.listed.clear();
        self.starts.clear();
        Ok(())
    }

    /// Writes index and footer, syncs file and directory and returns the table
    /// open for reading.
    pub fn finish(mut self) -> Result<Table> {
        if !self.block.is_empty() {
            self.close_block()?;
        }
        if !self.starts.is_empty() {
            self.close_partition()?;
        }
        if self.top.blocks.is_empty() {
            return Err(Error::InvalidOption("a table needs at least one entry"));
        }

        let mut section = Vec::new();
        for (number, block) in self.top.blocks.iter().enumerate() {
            let key = self.top.last_key(number);
            section.extend_from_slice(&(key.len() as u16).to_le_bytes());
            section.extend_from_slice(key);
            section.extend_from_slice(&block.offset.to_le_bytes());
            section.extend_from_slice(&block.len.to_le_bytes());
        }
        let index_len = write_section(&mut self.file, &mut section)?;
        let footer = Footer {
            index_offset: self.offset,
            index_len,
            entries: self.entries,
        };
        self.file.write_all(&footer.encode())?;
        let file = self
            .file
            .get_mut()
            .flush()
            .and_then(|()| self.file.get_ref().sync_all());
        file?;
        wal::sync_parent(&self.path)?;

        self.top.keys.shrink_to_fit();
        self.top.blocks.shrink_to_fit();
        let file = File::open(&self.path)?;
        let top = std::mem::take(&mut self.top);
        let mut table = Table::assemble(self.path.clone(), file, top, &self.options);
        table.bytes = self.offset + u64::from(index_len) + FOOTER_LEN as u64;
        table.smallest = self.smallest.as_slice().into();
        table.entries = self.entries;
        for (number, payload) in self.pins.drain(..) {
            *table.reserved.get_mut() += payload.len();
            // Each number comes once.
            let _ = table.pinned[number].set(payload);
        }
        Ok(table)
    }
}

impl Drop for TableWriter {
    fn drop(&mut self) {
        // Pins that no table took over, because writing did not finish.
        for (_, payload) in &self.pins {
            self.options
                .memory
                .used
                .fetch_sub(payload.len(), Ordering::Relaxed);
        }
    }
}

fn too_large() -> Error {
    Error::InvalidOption("table too large for its index")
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

/// `None` unless the partitions have ascending last keys, do not overlap and
/// the last one ends at `end`.
fn decode_top(mut input: &[u8], end: u64) -> Option<Index> {
    let mut top = Index::default();
    let mut covered = 0;
    while !input.is_empty() {
        let key_len = usize::from(u16::from_le_bytes(wal::take_array(&mut input)?));
        if key_len > MAX_KEY_LEN {
            return None;
        }
        let key = wal::take(&mut input, key_len)?;
        let offset = u64::from_le_bytes(wal::take_array(&mut input)?);
        let len = u32::from_le_bytes(wal::take_array(&mut input)?);
        let ascending = top.blocks.is_empty() || top.last_key(top.blocks.len() - 1) < key;
        if offset < covered || (len as usize) <= CRC_LEN || !ascending {
            return None;
        }
        covered = offset.checked_add(u64::from(len))?;
        if covered > end {
            return None;
        }
        top.push(key, offset, len)?;
    }
    top.keys.shrink_to_fit();
    top.blocks.shrink_to_fit();
    (covered == end && !top.blocks.is_empty()).then_some(top)
}

struct Footer {
    /// The top level of the index.
    index_offset: u64,
    index_len: u32,
    entries: u64,
}

impl Footer {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(FOOTER_LEN);
        bytes.extend_from_slice(&self.index_offset.to_le_bytes());
        bytes.extend_from_slice(&self.index_len.to_le_bytes());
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

    /// Enough keys for several partitions, read with all of them pinned, some
    /// and none.
    #[test]
    fn partitions_past_the_memory_cap_are_read_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sst");
        let count = 20_000;
        write(&path, count);
        for cap in [0, 16 << 10, 64 << 20] {
            let options = TableOptions {
                memory: Arc::new(TableMemory::new(cap)),
                cache: Arc::new(BlockCache::new(0)),
                ..options()
            };
            let table = Table::open(&path, &options).unwrap();
            let top = table.top.memory();
            assert!(table.top.blocks.len() > 4, "{}", table.top.blocks.len());
            for i in 0..count {
                assert_eq!(table.get(&key(2 * i)).unwrap(), Some(entry(i)), "{i}");
                assert_eq!(table.get(&key(2 * i + 1)).unwrap(), None, "{i}");
                assert!(options.memory.used() <= cap.max(top), "{cap}");
            }
            assert_eq!(table.iter().map(Result::unwrap).count(), count as usize);
            drop(table);
            assert_eq!(options.memory.used(), 0);
        }
    }

    #[test]
    fn iter_ends_at_the_first_damaged_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sst");
        let table = write(&path, 200);
        let mut bytes = std::fs::read(&path).unwrap();
        let second = {
            let partition = table.read_payload(table.top.blocks[0]).unwrap();
            let listed = Partition::parse(&partition).unwrap().entry(1).unwrap();
            listed.offset as usize
        };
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
