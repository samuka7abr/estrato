//! Replay of a log made of arbitrary bytes: no panic, no allocation from a
//! garbage length, and the file it leaves reads the same as a sealed log.

#![no_main]

use std::fs;

use estrato_engine::Op;
use estrato_engine::wal::{MAGIC, Position, replay};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Random bytes rarely get past the header, and almost never past a checksum,
    // so the first byte also picks what is built around the rest.
    let (shape, data) = match data.split_first() {
        Some((first, rest)) => (first % 3, rest),
        None => (0, data),
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("000001.wal");
    let mut bytes = if shape == 0 {
        Vec::new()
    } else {
        MAGIC.to_vec()
    };
    if shape == 2 {
        // One record with a good checksum, to reach the decoding of payloads.
        let mut record = (data.len() as u32).to_le_bytes().to_vec();
        record.extend_from_slice(data);
        bytes.extend_from_slice(&crc32c::crc32c(&record).to_le_bytes());
        bytes.extend_from_slice(&record);
    } else {
        bytes.extend_from_slice(data);
    }
    fs::write(&path, bytes).unwrap();

    let mut first: Vec<Op> = Vec::new();
    if replay(&path, Position::Newest, |op| first.push(op)).is_err() {
        return;
    }
    // A file shorter than the header is left empty, and only `Newest` accepts it.
    if fs::metadata(&path).unwrap().len() == 0 {
        assert!(first.is_empty());
        return;
    }
    let mut again = Vec::new();
    replay(&path, Position::Sealed, |op| again.push(op)).unwrap();
    assert_eq!(first, again);
});
