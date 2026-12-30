//! A table made of arbitrary bytes: opening and reading it never panics and
//! never allocates from a garbage length.

#![no_main]

use std::fs;

use estrato_engine::sstable::{MAGIC, Table, TableOptions};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Random bytes never pass a checksum, so the first byte picks what is built
    // around the rest, with good checksums.
    let (shape, data) = match data.split_first() {
        Some((first, rest)) => (first % 4, rest),
        None => (0, data),
    };
    let bytes = match shape {
        // The whole file.
        0 => data.to_vec(),
        // One block of entries under a good index.
        1 => {
            let block = section(data);
            let partition = one_partition(block.len());
            table(block, partition)
        }
        // A partition over a good block.
        2 => table(one_block(), section(data)),
        // A filter in a good partition.
        _ => {
            let block = one_block();
            let mut partition = (data.len() as u32).to_le_bytes().to_vec();
            partition.extend_from_slice(data);
            partition.extend_from_slice(&entries(block.len()));
            table(block, section(&partition))
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("000001.sst");
    fs::write(&path, bytes).unwrap();

    let Ok(table) = Table::open(&path, &TableOptions::default()) else {
        return;
    };
    for key in [
        table.smallest(),
        table.largest(),
        &data[..data.len().min(8)],
    ] {
        let _ = table.get(key);
    }
    table.iter().for_each(drop);
});

fn section(payload: &[u8]) -> Vec<u8> {
    let mut section = payload.to_vec();
    section.extend_from_slice(&crc32c::crc32c(payload).to_le_bytes());
    section
}

/// A block with the key `k`.
fn one_block() -> Vec<u8> {
    section(b"\x01\x00k\x01\x01\x00\x00\x00v")
}

/// The entries of a partition that lists one block of `len` bytes, the key
/// `0xff`, with where the entry starts.
fn entries(len: usize) -> Vec<u8> {
    let mut entries = 1u16.to_le_bytes().to_vec();
    entries.push(0xff);
    entries.extend_from_slice(&0u64.to_le_bytes());
    entries.extend_from_slice(&(len as u32).to_le_bytes());
    entries.extend_from_slice(&0u32.to_le_bytes());
    entries.extend_from_slice(&1u32.to_le_bytes());
    entries
}

/// A partition with no filter.
fn one_partition(len: usize) -> Vec<u8> {
    let mut partition = 0u32.to_le_bytes().to_vec();
    partition.extend_from_slice(&entries(len));
    section(&partition)
}

/// Blocks, partition, top index and a footer that agrees with them.
fn table(mut bytes: Vec<u8>, partition: Vec<u8>) -> Vec<u8> {
    let mut top = 1u16.to_le_bytes().to_vec();
    top.push(0xff);
    top.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    top.extend_from_slice(&(partition.len() as u32).to_le_bytes());
    let top = section(&top);
    bytes.extend_from_slice(&partition);
    let mut footer = (bytes.len() as u64).to_le_bytes().to_vec();
    footer.extend_from_slice(&(top.len() as u32).to_le_bytes());
    footer.extend_from_slice(&1u64.to_le_bytes());
    footer.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&top);
    bytes.extend_from_slice(&section(&footer));
    bytes.extend_from_slice(&MAGIC);
    bytes
}
