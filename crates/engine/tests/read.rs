//! The read path over tables: the bloom filter and the block cache.

use std::collections::BTreeMap;

use bytes::Bytes;
use estrato_engine::{Engine, Options, Stats};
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

/// The filter can be turned on and off over the same data, which is how the
/// absent key scenario compares the two.
#[test]
fn tables_written_with_one_setting_open_with_the_other() {
    for (written, read) in [(10, 0), (0, 10)] {
        let (dir, engine) = filled(options(1 << 20, written), 500);
        drop(engine);
        let engine = Engine::open(dir.path(), options(1 << 20, read)).unwrap();
        for i in 0..499 {
            assert_eq!(engine.get(&key(i)).unwrap(), Some(value(i)), "{i}");
            assert_eq!(engine.get(&absent(i)).unwrap(), None, "{i}");
        }
        assert_eq!(engine.stats().bloom_negatives_total, 0, "{written} {read}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// A cache far smaller than the data, so that blocks come and go.
    #[test]
    fn reads_match_a_btree_map_while_the_cache_evicts(
        writes in prop::collection::vec((0u16..300, prop::option::weighted(0.8, 0u8..255)), 1..600),
        bits in prop_oneof![Just(0u8), Just(1), Just(10), Just(30)],
    ) {
        let options = Options { memtable_bytes: 1 << 10, block_bytes: 128, ..options(2 << 10, bits) };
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
            if number % 251 == 250 {
                drop(engine);
                engine = Engine::open(dir.path(), options.clone()).unwrap();
            }
        }
        for i in 0..300 {
            prop_assert_eq!(engine.get(&key(i)).unwrap(), model.get(&key(i)).cloned());
        }
    }
}
