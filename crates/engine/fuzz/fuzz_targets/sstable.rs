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
            let mut index = 1u16.to_le_bytes().to_vec();
            index.push(0xff);
            index.extend_from_slice(&0u64.to_le_bytes());
            index.extend_from_slice(&(block.len() as u32).to_le_bytes());
            table(block, Vec::new(), section(&index))
        }
        // An index over a good block.
        2 => table(one_block(), Vec::new(), section(data)),
        // A filter over a good block and index.
        _ => {
            let block = one_block();
            let mut index = b"\x01\x00k".to_vec();
            index.extend_from_slice(&0u64.to_le_bytes());
            index.extend_from_slice(&(block.len() as u32).to_le_bytes());
            table(block, section(data), section(&index))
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

/// Blocks, filter, index and a footer that agrees with them.
fn table(mut bytes: Vec<u8>, filter: Vec<u8>, index: Vec<u8>) -> Vec<u8> {
    let data_end = bytes.len() as u64;
    bytes.extend_from_slice(&filter);
    let index_offset = bytes.len() as u64;
    bytes.extend_from_slice(&index);
    let mut footer = index_offset.to_le_bytes().to_vec();
    footer.extend_from_slice(&(index.len() as u32).to_le_bytes());
    footer.extend_from_slice(&data_end.to_le_bytes());
    footer.extend_from_slice(&(filter.len() as u32).to_le_bytes());
    footer.extend_from_slice(&1u64.to_le_bytes());
    footer.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&section(&footer));
    bytes.extend_from_slice(&MAGIC);
    bytes
}
