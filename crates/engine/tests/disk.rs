//! Data on disk: flush, the tables, the manifest and what a crash leaves.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bytes::Bytes;
use estrato_engine::wal::Wal;
use estrato_engine::{Engine, Error, FsyncPolicy, Options, WriteBatch};
use proptest::prelude::*;

/// Small enough that a few writes fill a memtable and a few entries a block.
fn small() -> Options {
    Options {
        memtable_bytes: 4 << 10,
        block_bytes: 256,
        ..Options::default()
    }
}

fn open(dir: &Path) -> Engine {
    Engine::open(dir, small()).unwrap()
}

fn key(i: u32) -> Bytes {
    format!("key:{i:08}").into()
}

fn value(i: u32, round: u32) -> Bytes {
    format!("{round}:{i}:{}", "v".repeat(100)).into()
}

/// The files of `dir` with this extension, in name order.
fn files(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .collect();
    files.sort();
    files
}

#[test]
fn data_larger_than_the_memtable_is_read_from_tables() {
    let dir = tempfile::tempdir().unwrap();
    // No compaction: one table for each flush, to read through many of them.
    let options = Options {
        compaction_trigger: 1000,
        stall_tables: 1001,
        ..small()
    };
    let engine = Engine::open(dir.path(), options.clone()).unwrap();
    for i in 0..2000 {
        engine.put(key(i), value(i, 0)).unwrap();
    }
    engine.flush().unwrap();

    let stats = engine.stats();
    assert!(stats.tables > 10, "{stats:?}");
    assert_eq!(stats.flushes_total, stats.tables);
    assert_eq!(stats.memtable_active_bytes, 0);
    assert_eq!(stats.memtable_frozen_bytes, 0);
    assert!(stats.table_bytes > 200_000);
    assert_eq!(files(dir.path(), "sst").len() as u64, stats.tables);
    for i in 0..2000 {
        assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i, 0)), "{i}");
    }
    assert_eq!(engine.get(b"key:").unwrap(), None);
    assert_eq!(engine.get(b"key:00000000x").unwrap(), None);
    assert_eq!(engine.get(b"zzz").unwrap(), None);
    drop(engine);

    let engine = Engine::open(dir.path(), options).unwrap();
    assert_eq!(engine.stats().tables, stats.tables);
    for i in 0..2000 {
        assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i, 0)), "{i}");
    }
}

/// RF5 and RF6: the newest version wins, wherever the older ones are.
#[test]
fn newer_tables_hide_older_ones_and_tombstones_hide_values() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for i in 0..100 {
        engine.put(key(i), value(i, 0)).unwrap();
    }
    engine.flush().unwrap();
    for i in (0..100).step_by(2) {
        engine.put(key(i), value(i, 1)).unwrap();
    }
    for i in (0..100).step_by(5) {
        assert!(engine.delete(key(i)).unwrap(), "{i}");
    }
    engine.flush().unwrap();
    for i in (0..100).step_by(10) {
        assert!(!engine.delete(key(i)).unwrap(), "{i} is already deleted");
    }
    engine.put(key(5), value(5, 2)).unwrap();

    let check = |engine: &Engine| {
        for i in 0..100 {
            let expected = match i {
                5 => Some(value(5, 2)),
                i if i % 5 == 0 => None,
                i => Some(value(i, u32::from(i % 2 == 0))),
            };
            assert_eq!(engine.get(&key(i)).unwrap(), expected, "{i}");
        }
    };
    check(&engine);
    engine.flush().unwrap();
    check(&engine);
    drop(engine);
    check(&open(dir.path()));
}

#[test]
fn a_flushed_log_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for i in 0..500 {
        engine.put(key(i), value(i, 0)).unwrap();
    }
    engine.flush().unwrap();
    let logs = files(dir.path(), "wal");
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(fs::metadata(&logs[0]).unwrap().len(), 8, "only the header");
}

/// RF9 as far as stage 3 goes: writes wait for the flush, so the memtables
/// stay at their caps.
#[test]
fn the_memtables_stay_within_their_caps() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    let one_write = 400;
    for i in 0..3000 {
        engine.put(key(i), value(i, 0)).unwrap();
        let stats = engine.stats();
        assert!(stats.memtable_active_bytes <= 4096 + one_write, "{stats:?}");
        assert!(stats.memtable_frozen_bytes <= 4096 + one_write, "{stats:?}");
    }
}

/// Overwriting one key never fills a memtable, but the log must not grow
/// for ever.
#[test]
fn overwrites_alone_still_rotate_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for round in 0..2000 {
        engine.put("hot", value(0, round)).unwrap();
    }
    engine.flush().unwrap();
    assert!(engine.stats().flushes_total > 3);
    assert_eq!(engine.get(b"hot").unwrap(), Some(value(0, 1999)));
}

/// A crash between the rotation of the log and the flush leaves two logs.
#[test]
fn two_logs_and_half_a_flush_are_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("old", "1").unwrap();
    engine.put("both", "old").unwrap();
    drop(engine);
    let mut batch = WriteBatch::new();
    batch.put("both", "new").unwrap();
    batch.delete("old").unwrap();
    Wal::create(&dir.path().join("000009.wal"))
        .unwrap()
        .append(&batch)
        .unwrap();
    // A table that never made it into the manifest, and half a manifest.
    fs::write(dir.path().join("000007.sst"), b"half a table").unwrap();
    fs::write(dir.path().join("MANIFEST.tmp"), b"half").unwrap();

    for _ in 0..2 {
        let engine = open(dir.path());
        assert_eq!(engine.get(b"both").unwrap(), Some("new".into()));
        assert_eq!(engine.get(b"old").unwrap(), None);
        assert!(!dir.path().join("000007.sst").exists());
        assert!(!dir.path().join("MANIFEST.tmp").exists());
        assert_eq!(files(dir.path(), "wal").len(), 1);
    }
}

/// A log that the manifest says is flushed must not come back.
#[test]
fn a_flushed_log_that_survived_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("k", "old").unwrap();
    let stale = fs::read(dir.path().join("000001.wal")).unwrap();
    engine.put("k", "new").unwrap();
    engine.flush().unwrap();
    drop(engine);
    fs::write(dir.path().join("000001.wal"), stale).unwrap();

    let engine = open(dir.path());
    assert_eq!(engine.get(b"k").unwrap(), Some("new".into()));
    assert!(!dir.path().join("000001.wal").exists());
}

/// Files that are not listed are deleted, so a lost manifest must not make
/// every table a leftover.
#[test]
fn tables_without_a_manifest_stop_the_open_and_stay() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("k", "v").unwrap();
    engine.flush().unwrap();
    drop(engine);
    fs::remove_file(dir.path().join("MANIFEST")).unwrap();

    assert!(matches!(
        Engine::open(dir.path(), small()),
        Err(Error::Corrupted { .. })
    ));
    assert_eq!(files(dir.path(), "sst").len(), 1);
}

/// Flips one byte of `path`, `at` bytes from the start, or from the end if
/// negative.
fn damage(path: &Path, at: i64) {
    let mut bytes = fs::read(path).unwrap();
    let at = usize::try_from(at).unwrap_or_else(|_| bytes.len() - (-at) as usize);
    bytes[at] ^= 0x40;
    fs::write(path, bytes).unwrap();
}

#[test]
fn a_store_is_created_under_directories_that_do_not_exist_yet() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("a/b/c");
    let engine = open(&dir);
    engine.put("k", "v").unwrap();
    drop(engine);
    assert_eq!(open(&dir).get(b"k").unwrap(), Some("v".into()));
}

#[test]
fn a_damaged_block_is_an_error_and_not_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("k", "value").unwrap();
    engine.flush().unwrap();
    damage(&files(dir.path(), "sst")[0], 10);

    assert!(matches!(engine.get(b"k"), Err(Error::Corrupted { .. })));
}

#[test]
fn damage_in_the_manifest_or_in_a_table_index_stops_the_open() {
    for (file, at) in [("MANIFEST", 20), ("sst", -60), ("sst", -20), ("sst", -1)] {
        let dir = tempfile::tempdir().unwrap();
        let engine = open(dir.path());
        engine.put("k", "value").unwrap();
        engine.flush().unwrap();
        drop(engine);
        let path = match file {
            "sst" => files(dir.path(), "sst").remove(0),
            name => dir.path().join(name),
        };
        damage(&path, at);

        let opened = Engine::open(dir.path(), small());
        assert!(
            matches!(opened, Err(Error::Corrupted { .. })),
            "{file} at {at}: {opened:?}"
        );
        assert_eq!(files(dir.path(), "sst").len(), 1);
    }
}

#[test]
fn a_missing_table_stops_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("k", "value").unwrap();
    engine.flush().unwrap();
    drop(engine);
    fs::remove_file(&files(dir.path(), "sst")[0]).unwrap();

    assert!(Engine::open(dir.path(), small()).is_err());
}

#[test]
fn a_failed_flush_disables_writes_and_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("k", "v").unwrap();
    // The next log takes number 2 and the table number 3: a directory in its
    // place makes the flush fail.
    fs::create_dir(dir.path().join("000003.sst")).unwrap();

    assert!(engine.flush().is_err());
    assert!(matches!(engine.put("after", "1"), Err(Error::Poisoned)));
    assert_eq!(engine.get(b"k").unwrap(), Some("v".into()));
    drop(engine);
    fs::remove_dir(dir.path().join("000003.sst")).unwrap();

    let engine = open(dir.path());
    assert_eq!(engine.get(b"k").unwrap(), Some("v".into()));
    engine.put("after", "1").unwrap();
}

/// Opening a file in a sealed state must not depend on the newest log: a torn
/// record there still ends the replay.
#[test]
fn a_torn_newest_log_after_a_flush_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("flushed", "1").unwrap();
    engine.flush().unwrap();
    engine.put("kept", "2").unwrap();
    engine.put("torn", "3").unwrap();
    drop(engine);
    let log = files(dir.path(), "wal").remove(0);
    let len = fs::metadata(&log).unwrap().len();
    let file = OpenOptions::new().write(true).open(&log).unwrap();
    file.set_len(len - 1).unwrap();

    let engine = open(dir.path());
    assert_eq!(engine.get(b"flushed").unwrap(), Some("1".into()));
    assert_eq!(engine.get(b"kept").unwrap(), Some("2".into()));
    assert_eq!(engine.get(b"torn").unwrap(), None);
}

#[test]
fn readers_never_miss_a_key_while_it_moves_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        fsync: FsyncPolicy::Interval(std::time::Duration::from_millis(1)),
        ..small()
    };
    let engine = Engine::open(dir.path(), options).unwrap();
    for i in 0..20 {
        engine.put(key(i), value(i, 0)).unwrap();
    }
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    for i in 0..20 {
                        assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i, 0)), "{i}");
                    }
                }
            });
        }
        for i in 20..3000 {
            engine.put(key(i), value(i, 0)).unwrap();
        }
        done.store(true, Ordering::Release);
    });
}

#[test]
fn a_caller_that_owns_its_bytes_hands_them_over() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    let stored = Bytes::from(vec![7; 100]);
    let mut batch = WriteBatch::new();
    batch.put("k", stored.clone()).unwrap();
    batch.delete("other").unwrap();

    assert_eq!(engine.write_owned(&mut batch).unwrap(), [false]);
    assert!(batch.is_empty());
    let read = engine.get(b"k").unwrap().unwrap();
    assert_eq!(read.as_ptr(), stored.as_ptr(), "no copy in the engine");
}

#[derive(Debug, Clone)]
enum Action {
    Write(Vec<(u8, Option<Vec<u8>>)>),
    Flush,
    Reopen,
}

fn actions() -> impl Strategy<Value = Vec<Action>> {
    let op = (
        0u8..48,
        prop::option::weighted(0.7, prop::collection::vec(any::<u8>(), 0..300)),
    );
    let action = prop_oneof![
        12 => prop::collection::vec(op, 0..8).prop_map(Action::Write),
        1 => Just(Action::Flush),
        1 => Just(Action::Reopen),
    ];
    prop::collection::vec(action, 1..80)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn behaves_like_a_btree_map_with_data_on_disk(actions in actions()) {
        let dir = tempfile::tempdir().unwrap();
        let options = Options { memtable_bytes: 1 << 10, block_bytes: 64, ..Options::default() };
        let mut engine = Engine::open(dir.path(), options.clone()).unwrap();
        let mut model = BTreeMap::<Bytes, Bytes>::new();

        for action in actions {
            match action {
                Action::Write(ops) => {
                    let mut batch = WriteBatch::new();
                    let mut existed = Vec::new();
                    for (key, value) in ops {
                        let key = Bytes::from(vec![key]);
                        match value {
                            Some(value) => {
                                let value = Bytes::from(value);
                                batch.put(key.clone(), value.clone()).unwrap();
                                model.insert(key, value);
                            }
                            None => {
                                batch.delete(key.clone()).unwrap();
                                existed.push(model.remove(&key).is_some());
                            }
                        }
                    }
                    prop_assert_eq!(engine.write(&batch).unwrap(), existed);
                }
                Action::Flush => engine.flush().unwrap(),
                Action::Reopen => {
                    drop(engine);
                    engine = Engine::open(dir.path(), options.clone()).unwrap();
                }
            }
            for key in 0u8..48 {
                prop_assert_eq!(engine.get(&[key]).unwrap(), model.get(&[key][..]).cloned());
            }
        }
    }
}
