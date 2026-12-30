//! Compaction and the write brake, against real directories.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bytes::Bytes;
use estrato_engine::{Engine, Error, Options, WriteBatch};
use proptest::prelude::*;

/// Compacts as early and brakes as early as the options allow.
fn eager() -> Options {
    Options {
        memtable_bytes: 4 << 10,
        block_bytes: 256,
        compaction_trigger: 2,
        stall_tables: 3,
        ..Options::default()
    }
}

fn open(dir: &Path) -> Engine {
    Engine::open(dir, eager()).unwrap()
}

fn key(i: u32) -> Bytes {
    format!("key:{i:08}").into()
}

fn value(i: u32, round: u32) -> Bytes {
    format!("{round}:{i}:{}", "v".repeat(100)).into()
}

fn tables(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|found| found == "sst"))
        .collect();
    files.sort();
    files
}

/// RF7: the disk does not grow with the number of overwrites.
#[test]
fn overwrites_do_not_grow_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    let live = 500 * (key(0).len() + value(0, 0).len()) as u64;
    for round in 0..20 {
        for i in 0..500 {
            engine.put(key(i), value(i, round)).unwrap();
        }
        engine.wait_idle().unwrap();
        let stats = engine.stats();
        assert!(stats.table_bytes < 3 * live, "round {round}: {stats:?}");
    }

    let stats = engine.stats();
    assert!(stats.compactions_total > 0);
    assert!(stats.compaction_read_bytes_total > stats.compaction_written_bytes_total);
    assert_eq!(tables(dir.path()).len() as u64, stats.tables);
    for i in 0..500 {
        assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i, 19)), "{i}");
    }
}

/// RF6: a deleted key stays deleted, and once the oldest table is merged its
/// tombstone goes too.
#[test]
fn deleted_keys_do_not_come_back_and_leave_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for i in 0..1000 {
        engine.put(key(i), value(i, 0)).unwrap();
    }
    for i in 0..1000 {
        assert!(engine.delete(key(i)).unwrap(), "{i}");
    }
    engine.flush().unwrap();
    engine.wait_idle().unwrap();
    for i in 0..1000 {
        assert_eq!(engine.get(&key(i)).unwrap(), None, "{i}");
    }
    // What stays is at most the newest tables, which nothing has merged yet.
    assert!(
        engine.stats().table_bytes < 20 << 10,
        "{:?}",
        engine.stats()
    );
    drop(engine);
    let engine = open(dir.path());
    for i in 0..1000 {
        assert_eq!(engine.get(&key(i)).unwrap(), None, "{i}");
    }
}

/// RF9: writes wait for compaction, so the list of tables stays short.
#[test]
fn the_number_of_tables_is_capped() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for i in 0..5000 {
        engine.put(key(i), value(i, 0)).unwrap();
        let tables = engine.stats().tables;
        assert!(tables <= 3, "{tables} tables after write {i}");
    }
}

#[test]
fn readers_never_miss_a_key_while_tables_are_merged() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    for i in 0..50 {
        engine.put(key(i), value(i, 0)).unwrap();
    }
    engine.flush().unwrap();
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    for i in 0..50 {
                        assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i, 0)), "{i}");
                    }
                }
            });
        }
        for i in 50..5000 {
            engine.put(key(i), value(i, 0)).unwrap();
        }
        done.store(true, Ordering::Release);
    });
    engine.wait_idle().unwrap();
    assert!(engine.stats().compactions_total > 2);
}

/// Closing gives up the compaction under way; its inputs are all still there.
#[test]
fn closing_in_the_middle_of_a_compaction_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for round in 0..20 {
        let engine = open(dir.path());
        for i in 0..200 {
            engine.put(key(i), value(i, round)).unwrap();
        }
        drop(engine);
        let engine = open(dir.path());
        engine.wait_idle().unwrap();
        for i in 0..200 {
            assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i, round)), "{i}");
        }
        assert_eq!(tables(dir.path()).len() as u64, engine.stats().tables);
    }
}

/// RF8: a compaction that died before the manifest leaves a table that the next
/// open deletes.
#[test]
fn a_table_that_never_reached_the_manifest_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine.put("k", "v").unwrap();
    engine.flush().unwrap();
    drop(engine);
    let orphan = dir.path().join("000999.sst");
    fs::copy(&tables(dir.path())[0], &orphan).unwrap();

    let engine = open(dir.path());
    assert!(!orphan.exists());
    assert_eq!(engine.get(b"k").unwrap(), Some("v".into()));
}

/// A compaction that cannot read its input stops the writes, keeps the inputs
/// and leaves no half table behind.
#[test]
fn a_failed_compaction_disables_writes_and_removes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let keep_tables = Options {
        compaction_trigger: 1000,
        stall_tables: 1001,
        ..eager()
    };
    let engine = Engine::open(dir.path(), keep_tables).unwrap();
    for round in 0..2 {
        for i in 0..20 {
            engine.put(key(i), value(i, round)).unwrap();
        }
        engine.flush().unwrap();
    }
    drop(engine);
    let before = tables(dir.path());
    // In the second data block: opening reads the first one.
    let mut bytes = fs::read(&before[0]).unwrap();
    bytes[600] ^= 1;
    fs::write(&before[0], bytes).unwrap();

    let engine = open(dir.path());
    assert!(matches!(engine.wait_idle(), Err(Error::Corrupted { .. })));
    assert!(matches!(engine.put("after", "1"), Err(Error::Poisoned)));
    assert_eq!(tables(dir.path()), before);
}

#[derive(Debug, Clone)]
enum Action {
    Write(Vec<(u8, Option<Vec<u8>>)>),
    Flush,
    Wait,
    Reopen,
}

fn actions() -> impl Strategy<Value = Vec<Action>> {
    let op = (
        0u8..48,
        prop::option::weighted(0.6, prop::collection::vec(any::<u8>(), 0..200)),
    );
    let action = prop_oneof![
        12 => prop::collection::vec(op, 0..8).prop_map(Action::Write),
        4 => Just(Action::Flush),
        1 => Just(Action::Wait),
        1 => Just(Action::Reopen),
    ];
    prop::collection::vec(action, 1..120)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn behaves_like_a_btree_map_while_compacting(
        actions in actions(),
        trigger in 2usize..5,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let options = Options {
            memtable_bytes: 1 << 10,
            block_bytes: 64,
            compaction_trigger: trigger,
            stall_tables: trigger + 2,
            ..Options::default()
        };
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
                Action::Wait => engine.wait_idle().unwrap(),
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
