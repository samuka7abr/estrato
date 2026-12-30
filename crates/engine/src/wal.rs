//! Write-ahead log. Format and recovery rules: docs/ARCHITECTURE.md.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use bytes::Bytes;

use crate::{Error, MAX_KEY_LEN, MAX_VALUE_LEN, Op, Result, WriteBatch};

/// Largest payload of a record, so that a garbage length is rejected before
/// anything is allocated. A writer splits groups that would pass it.
pub const MAX_RECORD_LEN: usize = 64 << 20;

/// First bytes of every log file.
pub const MAGIC: [u8; 8] = *b"ESTRWAL1";

/// Operation tags inside a record.
pub const KIND_PUT: u8 = 1;
pub const KIND_DELETE: u8 = 2;

/// `crc` and `len`, before the payload of each record.
const RECORD_HEADER: usize = 8;

/// Encode buffer kept between appends; a larger one is given back.
const KEPT_BUFFER: usize = 1 << 20;

/// The log being written.
#[derive(Debug)]
pub struct Wal {
    file: File,
    buffer: Vec<u8>,
}

impl Wal {
    /// Creates an empty log: writes the header and syncs file and directory.
    pub fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)?;
        Self::settle(file, path)
    }

    /// Reopens the newest log after [`replay`], to append to it. Writes the
    /// header if recovery left the file empty.
    ///
    /// File and directory are synced: what was just replayed may still be only
    /// in the page cache, and readers are about to see it.
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new().append(true).open(path)?;
        Self::settle(file, path)
    }

    fn settle(mut file: File, path: &Path) -> Result<Self> {
        if file.metadata()?.len() < MAGIC.len() as u64 {
            file.set_len(0)?;
            file.write_all(&MAGIC)?;
        }
        file.sync_all()?;
        sync_parent(path)?;
        Ok(Self {
            file,
            buffer: Vec::new(),
        })
    }

    /// Appends the batch as one record and returns the bytes written. The
    /// record is in the page cache when this returns, so it survives `kill -9`,
    /// and is durable only after a sync.
    ///
    /// After an error the end of the file is unknown: append nothing more.
    pub fn append(&mut self, batch: &WriteBatch) -> Result<u64> {
        let mut ops = batch.ops();
        let mut written = 0;
        while !ops.is_empty() {
            let count = encode_record(&mut self.buffer, ops);
            self.file.write_all(&self.buffer)?;
            written += self.buffer.len() as u64;
            ops = &ops[count..];
        }
        self.buffer.clear();
        self.buffer.shrink_to(KEPT_BUFFER);
        Ok(written)
    }

    pub fn sync(&mut self) -> Result<()> {
        // `fdatasync`: it flushes the new length, not the timestamps.
        Ok(self.file.sync_data()?)
    }

    /// A second handle to the file, so that the interval `fsync` does not hold
    /// the writer while the disk works.
    pub fn sync_handle(&self) -> Result<File> {
        Ok(self.file.try_clone()?)
    }

    /// A log whose writes fail, to test what the engine does then.
    #[cfg(test)]
    pub(crate) fn read_only(path: &Path) -> Self {
        Self {
            file: File::open(path).unwrap(),
            buffer: Vec::new(),
        }
    }
}

/// Fills `buffer` with one record holding as many of `ops` as fit, at least one,
/// and returns how many that was.
fn encode_record(buffer: &mut Vec<u8>, ops: &[Op]) -> usize {
    buffer.clear();
    // `crc`, `len` and `count` are filled at the end.
    buffer.resize(RECORD_HEADER + 4, 0);
    let mut count = 0;
    for op in ops {
        let value_len = match op {
            Op::Put { value, .. } => 4 + value.len(),
            Op::Delete { .. } => 0,
        };
        let size = 1 + 2 + op.key().len() + value_len;
        if count > 0 && buffer.len() - RECORD_HEADER + size > MAX_RECORD_LEN {
            break;
        }
        // `WriteBatch` has checked both lengths, so the casts keep every bit.
        match op {
            Op::Put { key, value } => {
                buffer.push(KIND_PUT);
                buffer.extend_from_slice(&(key.len() as u16).to_le_bytes());
                buffer.extend_from_slice(key);
                buffer.extend_from_slice(&(value.len() as u32).to_le_bytes());
                buffer.extend_from_slice(value);
            }
            Op::Delete { key } => {
                buffer.push(KIND_DELETE);
                buffer.extend_from_slice(&(key.len() as u16).to_le_bytes());
                buffer.extend_from_slice(key);
            }
        }
        count += 1;
    }
    let len = (buffer.len() - RECORD_HEADER) as u32;
    buffer[4..8].copy_from_slice(&len.to_le_bytes());
    buffer[8..12].copy_from_slice(&(count as u32).to_le_bytes());
    let crc = crc32c::crc32c(&buffer[4..]);
    buffer[..4].copy_from_slice(&crc.to_le_bytes());
    count
}

/// Where a log stands, which decides what damage in it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// The last one written: a bad record ends it, and the file is truncated.
    Newest,
    /// Synced before a newer one was started: a bad record is corruption.
    Sealed,
}

/// Calls `apply` for every operation of every valid record, in order.
///
/// An I/O error is returned as it is and truncates nothing.
pub fn replay(path: &Path, position: Position, mut apply: impl FnMut(Op)) -> Result<()> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(256 << 10, file);
    // Bytes of `path` that hold the header and whole records.
    let mut valid = 0;

    if len >= MAGIC.len() as u64 {
        let mut magic = [0; MAGIC.len()];
        reader.read_exact(&mut magic)?;
        // A crash inside `Wal::create` can leave the length of the header and
        // none of its bytes. Nothing was acknowledged from such a log.
        let unwritten = len == MAGIC.len() as u64 && magic == [0; MAGIC.len()];
        if !unwritten {
            if magic != MAGIC {
                return Err(corrupted(path, "not a write-ahead log"));
            }
            valid = MAGIC.len() as u64;

            let mut payload = Vec::new();
            while read_record(&mut reader, len - valid, &mut payload)? {
                decode(&payload, &mut apply).ok_or_else(|| {
                    corrupted(path, "record with a valid checksum and a bad payload")
                })?;
                valid += (RECORD_HEADER + payload.len()) as u64;
            }
            if valid == len {
                return Ok(());
            }
        }
    }

    match position {
        Position::Sealed => Err(corrupted(path, "damaged record in a sealed log")),
        Position::Newest => {
            // A write cut short leaves nothing whole after it. Records that
            // follow the damage were acknowledged: dropping them is not ours
            // to decide.
            if valid > 0 && records_follow(path, valid + 1, len)? {
                return Err(corrupted(
                    path,
                    "damaged record followed by whole ones, not a torn tail",
                ));
            }
            let file = OpenOptions::new().write(true).open(path)?;
            file.set_len(valid)?;
            file.sync_all()?;
            Ok(())
        }
    }
}

/// Whether records that were fully written start at or after `from`: two in a
/// row, or one that ends the file. One alone could be bytes of a value that was
/// cut, which happens to look like a record.
fn records_follow(path: &Path, from: u64, len: u64) -> io::Result<bool> {
    /// Bytes of a record needed to tell whether it is worth reading.
    const PEEK: usize = RECORD_HEADER + 7;
    let file = File::open(path)?;
    let mut window = vec![0; 64 << 10];
    let mut payload = Vec::new();
    let mut start = from;
    while start + PEEK as u64 <= len {
        let read = window.len().min((len - start) as usize);
        file.read_exact_at(&mut window[..read], start)?;
        for (at, peek) in window[..read].windows(PEEK).enumerate() {
            let at = start + at as u64;
            if plausible(peek, len - at) && whole_from(&file, at, len, &mut payload)? {
                return Ok(true);
            }
        }
        start += (read - PEEK + 1) as u64;
    }
    Ok(false)
}

/// Cheap checks of the first bytes of a record, which nearly no other bytes
/// pass, before its checksum is computed.
fn plausible(peek: &[u8], remaining: u64) -> bool {
    let mut input = &peek[4..];
    let (Some(size), Some(count), Some([kind]), Some(key_len)) = (
        take_array(&mut input).map(u32::from_le_bytes),
        take_array(&mut input).map(u32::from_le_bytes),
        take_array(&mut input),
        take_array(&mut input).map(u16::from_le_bytes),
    ) else {
        return false;
    };
    let size = size as usize;
    size <= MAX_RECORD_LEN
        && (RECORD_HEADER + size) as u64 <= remaining
        // Count, then at least a tag and a key length per operation.
        && count >= 1
        && size >= 4 + 3 * count as usize
        && (kind == KIND_PUT || kind == KIND_DELETE)
        && usize::from(key_len) <= MAX_KEY_LEN
}

fn whole_from(file: &File, at: u64, len: u64, payload: &mut Vec<u8>) -> io::Result<bool> {
    let mut reader = file;
    reader.seek(SeekFrom::Start(at))?;
    if !read_record(&mut reader, len - at, payload)? {
        return Ok(false);
    }
    let next = at + (RECORD_HEADER + payload.len()) as u64;
    Ok(next == len || read_record(&mut reader, len - next, payload)?)
}

/// Reads the next record into `payload`. `false` means that the `remaining`
/// bytes of the file do not start with a whole record with a good checksum.
fn read_record(reader: &mut impl Read, remaining: u64, payload: &mut Vec<u8>) -> io::Result<bool> {
    if remaining < RECORD_HEADER as u64 {
        return Ok(false);
    }
    let mut crc = [0; 4];
    let mut len = [0; 4];
    reader.read_exact(&mut crc)?;
    reader.read_exact(&mut len)?;
    let size = u32::from_le_bytes(len) as usize;
    if size > MAX_RECORD_LEN || size as u64 > remaining - RECORD_HEADER as u64 {
        return Ok(false);
    }
    payload.resize(size, 0);
    reader.read_exact(payload)?;
    Ok(crc32c::crc32c_append(crc32c::crc32c(&len), payload) == u32::from_le_bytes(crc))
}

/// `None` if the payload does not follow the format. Keys and values are copied
/// out, so that none of them keeps a whole record alive.
fn decode(mut payload: &[u8], apply: &mut impl FnMut(Op)) -> Option<()> {
    let input = &mut payload;
    let count = u32::from_le_bytes(take_array(input)?);
    for _ in 0..count {
        let [kind] = take_array(input)?;
        let key_len = usize::from(u16::from_le_bytes(take_array(input)?));
        if key_len > MAX_KEY_LEN {
            return None;
        }
        let key = Bytes::copy_from_slice(take(input, key_len)?);
        apply(match kind {
            KIND_PUT => {
                let value_len = u32::from_le_bytes(take_array(input)?) as usize;
                if value_len > MAX_VALUE_LEN {
                    return None;
                }
                let value = Bytes::copy_from_slice(take(input, value_len)?);
                Op::Put { key, value }
            }
            KIND_DELETE => Op::Delete { key },
            _ => return None,
        });
    }
    input.is_empty().then_some(())
}

pub(crate) fn take<'a>(input: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, rest) = input.split_at_checked(len)?;
    *input = rest;
    Some(head)
}

pub(crate) fn take_array<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
    take(input, N)?.try_into().ok()
}

fn corrupted(path: &Path, reason: &'static str) -> Error {
    Error::Corrupted {
        path: path.to_owned(),
        reason,
    }
}

/// Makes the creation of `path` durable.
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(parent)?.sync_all()
}
