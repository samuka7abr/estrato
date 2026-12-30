//! The read path over tables: the bloom filter and the block cache.

use std::collections::BTreeMap;

use bytes::Bytes;
use estrato_engine::{Engine, Options, Read, Stats};
use proptest::prelude::*;

fn options(block_cache_bytes: usize, bloom_bits_per_key: u8) -> Options {
    Options {
        memtable_bytes: 16 << 10,
        block_bytes: 512,
        block_cache_bytes,
        bloom_bits_per_key,
        ..Options::default()
    }
}

fn key(i: u32) -> Bytes {
    format!("key:{i:08}").into()
}

/// Inside the range of the tables and in none of them.
fn absent(i: u32) -> Bytes {
    format!("key:{i:08}!").into()
}

fn value(i: u32) -> Bytes {
    format!("{i}:{}", "v".repeat(100)).into()
}

/// An engine with `count` keys in tables and nothing in memory.
fn filled(options: Options, count: u32) -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), options).unwrap();
    for i in 0..count {
        engine.put(key(i), value(i)).unwrap();
    }
    engine.flush().unwrap();
    (dir, engine)
}

fn block_reads(stats: Stats) -> u64 {
    stats.block_cache_hits_total + stats.block_cache_misses_total
}

#[test]
fn a_block_read_twice_comes_from_the_cache() {
    let (_dir, engine) = filled(options(1 << 20, 10), 500);
    assert_eq!(engine.get(&key(7)).unwrap(), Some(value(7)));
    let first = engine.stats();
    assert!(first.block_cache_misses_total > 0, "{first:?}");
    assert!(first.block_cache_bytes > 0, "{first:?}");

    assert_eq!(engine.get(&key(7)).unwrap(), Some(value(7)));
    let second = engine.stats();
    assert_eq!(
        second.block_cache_misses_total,
        first.block_cache_misses_total
    );
    assert!(second.block_cache_hits_total > first.block_cache_hits_total);
}

#[test]
fn the_cache_stays_within_its_cap() {
    let cap = 16 << 10;
    let (_dir, engine) = filled(options(cap, 10), 2000);
    for i in 0..2000 {
        assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i)), "{i}");
        let held = engine.stats().block_cache_bytes;
        assert!(held <= cap as u64, "{held}");
    }
    assert!(engine.stats().block_cache_bytes > 0);
}

#[test]
fn a_cache_of_zero_bytes_holds_nothing() {
    let (_dir, engine) = filled(options(0, 10), 500);
    for _ in 0..2 {
        assert_eq!(engine.get(&key(7)).unwrap(), Some(value(7)));
    }
    let stats = engine.stats();
    assert_eq!(stats.block_cache_bytes, 0);
    assert_eq!(stats.block_cache_hits_total, 0);
}

#[test]
fn the_filter_answers_most_absent_keys_without_a_block() {
    let (_dir, engine) = filled(options(1 << 20, 10), 2000);
    for i in 0..1999 {
        assert_eq!(engine.get(&absent(i)).unwrap(), None, "{i}");
    }
    let stats = engine.stats();
    assert!(stats.bloom_negatives_total > 1900, "{stats:?}");
    // Every block that was read was read for a false positive.
    assert_eq!(block_reads(stats), stats.bloom_false_positives_total);
    assert!(stats.bloom_false_positives_total < 100, "{stats:?}");
}

#[test]
fn without_a_filter_every_absent_key_reads_a_block() {
    let (_dir, engine) = filled(options(1 << 20, 0), 2000);
    for i in 0..1999 {
        assert_eq!(engine.get(&absent(i)).unwrap(), None, "{i}");
    }
    let stats = engine.stats();
    assert_eq!(stats.bloom_negatives_total, 0);
    assert_eq!(stats.bloom_false_positives_total, 0);
    // All but the few that fall between two tables.
    assert!(block_reads(stats) > 1900, "{stats:?}");
}

/// What `read` answers, finishing on the disk if it has to.
fn read(engine: &Engine, key: &[u8]) -> Option<Bytes> {
    match engine.read(key).unwrap() {
        Read::Ready(value) => value,
        Read::Disk(rest) => rest.wait().unwrap(),
    }
}

/// Drops the files of `dir` from the page cache. They are synced, so the next
/// read of each comes from the disk.
fn evict(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let file = std::fs::File::open(entry.unwrap().path()).unwrap();
        rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed).unwrap();
    }
}

/// On a disk filesystem, not in `/tmp`, which may be memory.
#[test]
fn a_read_that_needs_the_disk_says_so_and_finishes_there() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let engine = Engine::open(dir.path(), options(0, 10)).unwrap();
    for i in 0..2000 {
        engine.put(key(i), value(i)).unwrap();
    }
    engine.flush().unwrap();
    engine.wait_idle().unwrap();

    let mut from_disk = 0;
    for i in (0..2000).step_by(97) {
        evict(dir.path());
        match engine.read(&key(i)).unwrap() {
            Read::Ready(found) => assert_eq!(found, Some(value(i)), "{i}"),
            Read::Disk(rest) => {
                from_disk += 1;
                assert_eq!(rest.wait().unwrap(), Some(value(i)), "{i}");
            }
        }
        // Now it is in the page cache.
        assert!(
            matches!(engine.read(&key(i)).unwrap(), Read::Ready(Some(found)) if found == value(i))
        );
    }
    assert!(from_disk > 0);
}

/// A read that was started holds its tables, so compaction cannot take their
/// files away from under it.
#[test]
fn a_read_left_for_later_answers_as_of_its_start() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let engine = Engine::open(dir.path(), options(0, 10)).unwrap();
    engine.put(key(1), value(1)).unwrap();
    engine.flush().unwrap();
    evict(dir.path());
    let started = engine.read(&key(1)).unwrap();
    engine.put(key(1), value(2)).unwrap();
    engine.flush().unwrap();
    let found = match started {
        Read::Ready(found) => found,
        Read::Disk(rest) => rest.wait().unwrap(),
    };
    assert_eq!(found, Some(value(1)));
    assert_eq!(read(&engine, &key(1)), Some(value(2)));
}

/// The filter can be turned on and off over the same data, which is how the
/// absent key scenario compares the two.
#[test]
fn tables_written_with_one_setting_open_with_the_other() {
    for (written, read) in [(10, 0), (0, 10)] {
        let (dir, engine) = filled(options(1 << 20, written), 500);
        // No merge left for the next engine, which would rewrite the tables
        // with its own setting.
        engine.wait_idle().unwrap();
        drop(engine);
        let engine = Engine::open(dir.path(), options(1 << 20, read)).unwrap();
        for i in 0..499 {
            assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i)), "{i}");
            assert_eq!(engine.get(&absent(i)).unwrap(), None, "{i}");
        }
        assert_eq!(engine.stats().bloom_negatives_total, 0, "{written} {read}");
    }
}

/// With keys of the largest size the index is a large part of the data: what
/// stays in memory must not grow past its cap with it.
#[test]
fn indexes_and_filters_stay_within_their_cap() {
    let cap = 256 << 10;
    let options = Options {
        memtable_bytes: 1 << 20,
        table_memory_bytes: cap,
        block_cache_bytes: 64 << 10,
        ..Options::default()
    };
    let long = |i: u32| Bytes::from(format!("{i:0>1024}"));
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), options.clone()).unwrap();
    let count = 8000;
    for i in 0..count {
        engine.put(long(i), "v").unwrap();
    }
    engine.flush().unwrap();
    engine.wait_idle().unwrap();
    drop(engine);

    let engine = Engine::open(dir.path(), options).unwrap();
    // The top of each index is always held: a small part of 8 MiB of keys.
    let top = engine.stats().table_memory_bytes;
    assert!(top < 800 << 10, "{top}");
    for i in 0..count {
        assert_eq!(engine.get(&long(i)).unwrap(), Some("v".into()), "{i}");
    }
    let held = engine.stats().table_memory_bytes;
    assert!(held > top, "nothing was pinned");
    assert!(held <= top.max(cap as u64), "{held}");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// A cache far smaller than the data, so that blocks come and go.
    #[test]
    fn reads_match_a_btree_map_while_the_cache_evicts(
        writes in prop::collection::vec((0u16..300, prop::option::weighted(0.8, 0u8..255)), 1..600),
        bits in prop_oneof![Just(0u8), Just(1), Just(10), Just(30)],
        // No partition pinned, a few, all of them.
        table_memory_bytes in prop_oneof![Just(0usize), Just(1 << 10), Just(1 << 20)],
    ) {
        let options = Options { memtable_bytes: 1 << 10, block_bytes: 128, table_memory_bytes, ..options(2 << 10, bits) };
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), options.clone()).unwrap();
        let mut model = BTreeMap::<Bytes, Bytes>::new();
        for (number, (i, byte)) in writes.into_iter().enumerate() {
            let key = key(u32::from(i));
            match byte {
                Some(byte) => {
                    let value = Bytes::from(vec![byte; 20]);
                    engine.put(key.clone(), value.clone()).unwrap();
                    model.insert(key.clone(), value);
                }
                None => {
                    prop_assert_eq!(engine.delete(key.clone()).unwrap(), model.remove(&key).is_some());
                }
            }
            prop_assert_eq!(engine.get(&key).unwrap(), model.get(&key).cloned());
            prop_assert_eq!(read(&engine, &key), model.get(&key).cloned());
            if number % 251 == 250 {
                drop(engine);
                engine = Engine::open(dir.path(), options.clone()).unwrap();
            }
        }
        for i in 0..300 {
            prop_assert_eq!(engine.get(&key(i)).unwrap(), model.get(&key(i)).cloned());
            prop_assert_eq!(read(&engine, &key(i)), model.get(&key(i)).cloned());
        }
    }
}
