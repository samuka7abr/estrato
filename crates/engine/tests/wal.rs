//! The log on its own: format, torn tails and damage.

use std::fs;
use std::path::{Path, PathBuf};

use estrato_engine::wal::{MAGIC, MAX_RECORD_LEN, Position, Wal, replay};
use estrato_engine::{Error, MAX_VALUE_LEN, Op, WriteBatch};
use proptest::prelude::*;
use tempfile::TempDir;

fn new_log() -> (TempDir, PathBuf, Wal) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("000001.wal");
    let wal = Wal::create(&path).unwrap();
    (dir, path, wal)
}

fn put(key: &str, value: &str) -> WriteBatch {
    let mut batch = WriteBatch::new();
    batch
        .put(key.to_owned(), value.to_owned().into_bytes())
        .unwrap();
    batch
}

fn read(path: &Path, position: Position) -> Result<Vec<Op>, Error> {
    let mut ops = Vec::new();
    replay(path, position, |op| ops.push(op))?;
    Ok(ops)
}

fn keys(path: &Path) -> Vec<String> {
    read(path, Position::Newest)
        .unwrap()
        .iter()
        .map(|op| String::from_utf8_lossy(op.key()).into_owned())
        .collect()
}

#[test]
fn operations_come_back_in_order_across_reopens() {
    let (_dir, path, mut wal) = new_log();
    let mut batch = put("a", "1");
    batch.delete("b").unwrap();
    batch.put("", "").unwrap();
    wal.append(&batch).unwrap();
    wal.sync().unwrap();
    drop(wal);

    let mut wal = Wal::open(&path).unwrap();
    wal.append(&put("c", "3")).unwrap();

    let mut expected = batch.ops().to_vec();
    expected.extend_from_slice(put("c", "3").ops());
    assert_eq!(read(&path, Position::Sealed).unwrap(), expected);
}

#[test]
fn append_returns_the_growth_of_the_file() {
    let (_dir, path, mut wal) = new_log();
    let mut size = fs::metadata(&path).unwrap().len();
    assert_eq!(size, MAGIC.len() as u64);
    for batch in [put("k", "value"), WriteBatch::new(), put("k2", "")] {
        size += wal.append(&batch).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), size);
    }
}

#[test]
fn create_refuses_an_existing_log() {
    let (_dir, path, _wal) = new_log();
    assert!(Wal::create(&path).is_err());
}

/// RF3: a record cut at any byte is discarded and the earlier ones come back.
#[test]
fn a_torn_last_record_is_dropped_wherever_it_was_cut() {
    let (_dir, path, mut wal) = new_log();
    wal.append(&put("first", "1")).unwrap();
    wal.append(&put("second", "2")).unwrap();
    let whole = fs::metadata(&path).unwrap().len() as usize;
    let mut last = put("third", "3");
    last.delete("first").unwrap();
    wal.append(&last).unwrap();
    drop(wal);
    let bytes = fs::read(&path).unwrap();

    for cut in whole..bytes.len() {
        fs::write(&path, &bytes[..cut]).unwrap();
        assert_eq!(keys(&path), ["first", "second"], "cut at {cut}");
        assert_eq!(fs::metadata(&path).unwrap().len(), whole as u64);

        // What is appended afterwards is read back too.
        let mut wal = Wal::open(&path).unwrap();
        wal.append(&put("again", "4")).unwrap();
        assert_eq!(keys(&path), ["first", "second", "again"], "cut at {cut}");
    }
}

#[test]
fn a_bad_checksum_ends_the_newest_log() {
    let (_dir, path, mut wal) = new_log();
    wal.append(&put("first", "1")).unwrap();
    wal.append(&put("second", "2")).unwrap();
    drop(wal);
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();

    assert_eq!(keys(&path), ["first"]);
}

/// Damage with whole records after it is not what a crash leaves: what follows
/// was acknowledged, so nothing is thrown away.
#[test]
fn damage_in_the_middle_of_the_newest_log_is_an_error_and_keeps_the_file() {
    let (_dir, path, mut wal) = new_log();
    for i in 0..5 {
        wal.append(&put(&format!("key{i}"), "value")).unwrap();
    }
    drop(wal);
    let good = fs::read(&path).unwrap();
    let record = (good.len() - MAGIC.len()) / 5;

    // Every byte of the first and of the last but one, lengths included.
    for at in (0..record).chain(3 * record..4 * record) {
        for bit in [0x01, 0x80] {
            let mut damaged = good.clone();
            damaged[MAGIC.len() + at] ^= bit;
            fs::write(&path, &damaged).unwrap();
            assert!(
                matches!(read(&path, Position::Newest), Err(Error::Corrupted { .. })),
                "byte {at}"
            );
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
    }
}

/// A value may hold what looks like a record. Cut in the middle of it, the log
/// still ends in a torn record.
#[test]
fn a_torn_value_that_holds_a_record_is_still_a_torn_tail() {
    let (_dir, inner_path, mut inner) = new_log();
    inner.append(&put("inner", "record")).unwrap();
    drop(inner);
    let mut value = fs::read(&inner_path).unwrap()[MAGIC.len()..].to_vec();
    value.extend([b'x'; 100]);

    let (_dir, path, mut wal) = new_log();
    wal.append(&put("first", "1")).unwrap();
    let mut batch = WriteBatch::new();
    batch.put("outer", value).unwrap();
    wal.append(&batch).unwrap();
    drop(wal);
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() - 10]).unwrap();

    assert_eq!(keys(&path), ["first"]);
}

#[test]
fn a_newest_log_with_a_header_of_zeros_is_empty() {
    let (_dir, path, wal) = new_log();
    drop(wal);
    fs::write(&path, [0; MAGIC.len()]).unwrap();
    assert!(keys(&path).is_empty());

    let mut wal = Wal::open(&path).unwrap();
    wal.append(&put("k", "v")).unwrap();
    assert_eq!(keys(&path), ["k"]);
}

#[test]
fn damage_in_a_sealed_log_is_an_error_and_keeps_the_file() {
    let (_dir, path, mut wal) = new_log();
    wal.append(&put("first", "1")).unwrap();
    drop(wal);
    let bytes = fs::read(&path).unwrap();

    for damaged in [&bytes[..bytes.len() - 1], &bytes[..3]] {
        fs::write(&path, damaged).unwrap();
        assert!(matches!(
            read(&path, Position::Sealed),
            Err(Error::Corrupted { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), damaged);
    }
}

#[test]
fn zeros_and_a_huge_length_are_a_torn_tail() {
    let huge = [0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 1, 2, 3];
    for tail in [&[0; 4096][..], &huge[..]] {
        let (_dir, path, mut wal) = new_log();
        wal.append(&put("first", "1")).unwrap();
        drop(wal);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(tail);
        fs::write(&path, bytes).unwrap();

        assert_eq!(keys(&path), ["first"]);
    }
}

#[test]
fn a_newest_log_shorter_than_the_header_is_empty() {
    let (_dir, path, wal) = new_log();
    drop(wal);
    for cut in 0..MAGIC.len() {
        fs::write(&path, &MAGIC[..cut]).unwrap();
        assert!(keys(&path).is_empty());

        let mut wal = Wal::open(&path).unwrap();
        wal.append(&put("k", "v")).unwrap();
        assert_eq!(keys(&path), ["k"]);
    }
}

#[test]
fn another_file_is_not_truncated() {
    let (_dir, path, wal) = new_log();
    drop(wal);
    fs::write(&path, b"not a log at all").unwrap();
    assert!(matches!(
        read(&path, Position::Newest),
        Err(Error::Corrupted { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), b"not a log at all");
}

/// A crash cannot produce a bad payload under a good checksum.
#[test]
fn a_bad_payload_with_a_good_checksum_is_corruption() {
    let unknown_kind: &[u8] = &[1, 0, 0, 0, 9, 0, 0];
    let missing_op: &[u8] = &[2, 0, 0, 0, 2, 0, 0];
    let trailing: &[u8] = &[1, 0, 0, 0, 2, 0, 0, 7];
    let long_key: &[u8] = &[1, 0, 0, 0, 2, 0xff, 0xff];
    let empty: &[u8] = &[];

    for payload in [unknown_kind, missing_op, trailing, long_key, empty] {
        let (_dir, path, wal) = new_log();
        drop(wal);
        let mut record = (payload.len() as u32).to_le_bytes().to_vec();
        record.extend_from_slice(payload);
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&crc32c::crc32c(&record).to_le_bytes());
        bytes.extend_from_slice(&record);
        fs::write(&path, &bytes).unwrap();

        assert!(
            matches!(read(&path, Position::Newest), Err(Error::Corrupted { .. })),
            "{payload:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn a_group_above_the_record_limit_is_split() {
    let (_dir, path, mut wal) = new_log();
    let value = bytes::Bytes::from(vec![7; MAX_VALUE_LEN]);
    let mut batch = WriteBatch::new();
    let count = MAX_RECORD_LEN / MAX_VALUE_LEN + 3;
    for i in 0..count {
        batch.put(format!("{i:04}"), value.clone()).unwrap();
    }
    wal.append(&batch).unwrap();

    let first_len = u32::from_le_bytes(fs::read(&path).unwrap()[12..16].try_into().unwrap());
    assert!(first_len as usize <= MAX_RECORD_LEN);
    assert_eq!(read(&path, Position::Sealed).unwrap(), batch.ops());
}

proptest! {
    /// Whatever follows the header, replay neither panics nor finds something
    /// else the second time.
    #[test]
    fn replaying_damage_is_stable(
        batches in prop::collection::vec("[a-z]{0,8}", 0..4),
        flips in prop::collection::vec((any::<prop::sample::Index>(), 1u8..), 0..3),
        garbage in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let (_dir, path, mut wal) = new_log();
        for key in &batches {
            wal.append(&put(key, "v")).unwrap();
        }
        drop(wal);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(&garbage);
        for (at, bits) in flips {
            let at = MAGIC.len() + at.index((bytes.len() - MAGIC.len()).max(1));
            if let Some(byte) = bytes.get_mut(at) {
                *byte ^= bits;
            }
        }
        fs::write(&path, &bytes).unwrap();

        let first = match read(&path, Position::Newest) {
            Ok(first) => first,
            // Whole records after the damage: refused, and left as it is.
            Err(error) => {
                let corrupted = matches!(error, Error::Corrupted { .. });
                prop_assert!(corrupted, "{error}");
                prop_assert_eq!(fs::read(&path).unwrap(), bytes);
                return Ok(());
            }
        };
        prop_assert!(first.len() <= batches.len());
        for (op, key) in first.iter().zip(&batches) {
            prop_assert_eq!(&op.key()[..], key.as_bytes());
        }
        prop_assert_eq!(read(&path, Position::Sealed).unwrap(), first);
    }
}
