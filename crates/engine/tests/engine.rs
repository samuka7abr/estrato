//! The engine against a model, restarts included.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use estrato_engine::wal::{Position, Wal, replay};
use estrato_engine::{Engine, Error, FsyncPolicy, Options, WriteBatch};
use proptest::prelude::*;

fn options(fsync: FsyncPolicy) -> Options {
    Options {
        fsync,
        ..Options::default()
    }
}

const INTERVAL: FsyncPolicy = FsyncPolicy::Interval(Duration::from_millis(1));

#[test]
fn a_restart_keeps_every_write_and_delete() {
    for fsync in [FsyncPolicy::Always, INTERVAL] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), options(fsync)).unwrap();
        engine.put("a", "1").unwrap();
        engine.put("b", "2").unwrap();
        engine.put("a", "3").unwrap();
        engine.delete("b").unwrap();
        drop(engine);

        let engine = Engine::open(dir.path(), options(fsync)).unwrap();
        assert_eq!(engine.get(b"a").unwrap(), Some("3".into()));
        assert_eq!(engine.get(b"b").unwrap(), None);
    }
}

/// RF3 through the engine: what a crash leaves half written was never
/// acknowledged, and the store stays usable.
#[test]
fn a_torn_record_does_not_stop_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), Options::default()).unwrap();
    engine.put("kept", "1").unwrap();
    engine.put("torn", "2").unwrap();
    drop(engine);
    let log = dir.path().join("000001.wal");
    let len = fs::metadata(&log).unwrap().len();
    let file = OpenOptions::new().write(true).open(&log).unwrap();
    file.set_len(len - 1).unwrap();

    let engine = Engine::open(dir.path(), Options::default()).unwrap();
    assert_eq!(engine.get(b"kept").unwrap(), Some("1".into()));
    assert_eq!(engine.get(b"torn").unwrap(), None);
    engine.put("next", "3").unwrap();
    drop(engine);

    let engine = Engine::open(dir.path(), Options::default()).unwrap();
    assert_eq!(engine.get(b"next").unwrap(), Some("3".into()));
}

#[test]
fn logs_are_replayed_in_number_order() {
    let dir = tempfile::tempdir().unwrap();
    // Seven digits sort before six as text, and after them as numbers.
    for (name, value) in [
        ("999999.wal", "old"),
        ("1000000.wal", "new"),
        ("000007.wal", "oldest"),
    ] {
        let mut batch = WriteBatch::new();
        batch.put("k", value).unwrap();
        Wal::create(&dir.path().join(name))
            .unwrap()
            .append(&batch)
            .unwrap();
    }

    let engine = Engine::open(dir.path(), Options::default()).unwrap();
    assert_eq!(engine.get(b"k").unwrap(), Some("new".into()));
    engine.put("k", "newer").unwrap();
    drop(engine);

    let mut last = 0;
    replay(&dir.path().join("1000000.wal"), Position::Sealed, |_| {
        last += 1
    })
    .unwrap();
    assert_eq!(last, 2, "writes go on in the newest log");
}

#[test]
fn damage_in_an_older_log_stops_the_open() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["000001.wal", "000002.wal"] {
        let mut batch = WriteBatch::new();
        batch.put("k", "v").unwrap();
        Wal::create(&dir.path().join(name))
            .unwrap()
            .append(&batch)
            .unwrap();
    }
    let older = dir.path().join("000001.wal");
    let len = fs::metadata(&older).unwrap().len();
    let file = OpenOptions::new().write(true).open(&older).unwrap();
    file.set_len(len - 1).unwrap();

    assert!(matches!(
        Engine::open(dir.path(), Options::default()),
        Err(Error::Corrupted { .. })
    ));
}

#[test]
fn a_directory_has_one_engine_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), Options::default()).unwrap();
    assert!(matches!(
        Engine::open(dir.path(), Options::default()),
        Err(Error::Io(_))
    ));
    drop(engine);
    Engine::open(dir.path(), Options::default()).unwrap();
}

/// Group commit: a batch of many clients costs one `fsync`.
#[test]
fn a_batch_is_synced_once() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), Options::default()).unwrap();
    let mut batch = WriteBatch::new();
    for i in 0..64 {
        batch.put(format!("k{i}"), "v").unwrap();
    }
    engine.write(&batch).unwrap();
    engine.sync().unwrap();
    let stats = engine.stats();
    assert_eq!(stats.wal_fsyncs_total, 1);
    assert!(stats.wal_bytes_total > 64);
}

#[test]
fn the_interval_policy_syncs_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), options(INTERVAL)).unwrap();
    engine.put("k", "v").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while engine.stats().wal_fsyncs_total == 0 {
        assert!(Instant::now() < deadline, "no fsync");
        thread::yield_now();
    }
}

#[test]
fn readers_see_a_batch_whole_while_writers_run() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), options(INTERVAL)).unwrap();
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let writers: Vec<_> = (0..2)
            .map(|writer| {
                let engine = &engine;
                scope.spawn(move || {
                    for i in 0..200 {
                        let mut batch = WriteBatch::new();
                        batch.put(format!("{writer}-a"), i.to_string()).unwrap();
                        batch.put(format!("{writer}-b"), i.to_string()).unwrap();
                        engine.write(&batch).unwrap();
                    }
                })
            })
            .collect();
        scope.spawn(|| {
            let number = |key: &[u8]| -> Option<u32> {
                let value = engine.get(key).unwrap()?;
                Some(std::str::from_utf8(&value).unwrap().parse().unwrap())
            };
            while !done.load(Ordering::Acquire) {
                // `b` is read after `a`, so it can only be as new or newer.
                let a = number(b"0-a");
                let b = number(b"0-b");
                assert!(b >= a, "{a:?} {b:?}");
            }
        });
        for writer in writers {
            writer.join().unwrap();
        }
        done.store(true, Ordering::Release);
    });
}

#[derive(Debug, Clone)]
enum Action {
    Write(Vec<(u8, Option<Vec<u8>>)>),
    Reopen(bool),
}

fn actions() -> impl Strategy<Value = Vec<Action>> {
    let op = (
        0u8..16,
        prop::option::of(prop::collection::vec(any::<u8>(), 0..64)),
    );
    let action = prop_oneof![
        6 => prop::collection::vec(op, 0..6).prop_map(Action::Write),
        1 => any::<bool>().prop_map(Action::Reopen),
    ];
    prop::collection::vec(action, 1..40)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn behaves_like_a_btree_map_across_restarts(actions in actions()) {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), Options::default()).unwrap();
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
                Action::Reopen(interval) => {
                    drop(engine);
                    let fsync = if interval { INTERVAL } else { FsyncPolicy::Always };
                    engine = Engine::open(dir.path(), options(fsync)).unwrap();
                }
            }
            for key in 0u8..16 {
                prop_assert_eq!(engine.get(&[key]).unwrap(), model.get(&[key][..]).cloned());
            }
        }
    }
}

/// Numbers for the write path and for recovery, on the machine that runs it:
/// `cargo test --release -p estrato-engine --test engine -- --ignored --nocapture`
#[test]
#[ignore = "measurement, not a check"]
fn measure_the_write_path() {
    let value = Bytes::from(vec![b'v'; 512]);
    for (name, fsync, batch_len, writes) in [
        ("always, batch of 1", FsyncPolicy::Always, 1, 2_000),
        ("always, batch of 64", FsyncPolicy::Always, 64, 128_000),
        (
            "interval 100 ms, batch of 1",
            FsyncPolicy::Interval(Duration::from_millis(100)),
            1,
            200_000,
        ),
    ] {
        // Not in `/tmp`, which may be in memory and make `fsync` free.
        let dir = tempfile::tempdir_in(".").unwrap();
        let engine = Engine::open(dir.path(), options(fsync)).unwrap();
        let mut batch = WriteBatch::new();
        let started = Instant::now();
        for i in 0..writes / batch_len {
            batch.clear();
            for j in 0..batch_len {
                batch
                    .put(format!("key:{:011}0", i * batch_len + j), value.clone())
                    .unwrap();
            }
            engine.write(&batch).unwrap();
        }
        let elapsed = started.elapsed();
        let stats = engine.stats();
        println!(
            "{name}: {:.0} puts/s, {} fsyncs, {:.0} us per fsync",
            writes as f64 / elapsed.as_secs_f64(),
            stats.wal_fsyncs_total,
            stats.wal_fsync_nanos_total as f64 / 1e3 / stats.wal_fsyncs_total.max(1) as f64,
        );
        drop(engine);
        let started = Instant::now();
        let engine = Engine::open(dir.path(), options(fsync)).unwrap();
        println!(
            "  recovery of {:.1} MiB: {:.0} ms",
            stats.wal_bytes_total as f64 / (1 << 20) as f64,
            started.elapsed().as_secs_f64() * 1e3
        );
        drop(engine);
    }
}
