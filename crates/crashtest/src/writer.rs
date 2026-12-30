//! The process that gets killed when the target is the engine. It writes from
//! several threads and, after each write returns, prints the writer number on a
//! line of its standard output. The parent reads that pipe: it is the journal
//! outside the store, and what is in it survives the death of this process.

use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::thread;

use estrato_engine::{Engine, Op, Options, WriteBatch};

use crate::workload::Workload;

pub fn run(
    dir: &Path,
    options: Options,
    workload: Workload,
    cycle: u32,
    writers: u32,
) -> anyhow::Result<()> {
    let engine = Engine::open(dir, options)?;
    thread::scope(|scope| {
        for writer in 0..writers {
            let engine = &engine;
            scope.spawn(move || {
                let Err(error) = write(engine, workload, cycle, writer);
                eprintln!("writer {writer}: {error}");
                // The parent sees an exit instead of a kill and fails the run.
                process::exit(1);
            });
        }
    });
    Ok(())
}

fn write(
    engine: &Engine,
    workload: Workload,
    cycle: u32,
    writer: u32,
) -> anyhow::Result<std::convert::Infallible> {
    let mut batch = WriteBatch::new();
    for index in 0.. {
        batch.clear();
        for op in workload.batch(cycle, writer, index) {
            match op {
                Op::Put { key, value } => batch.put(key, value)?,
                Op::Delete { key } => batch.delete(key)?,
            }
        }
        engine.write(&batch)?;
        let mut journal = io::stdout().lock();
        writeln!(journal, "{writer}")?;
        journal.flush()?;
    }
    anyhow::bail!("ran out of batch numbers")
}
