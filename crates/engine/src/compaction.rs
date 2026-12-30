//! Size-tiered compaction: one thread merges neighbouring tables of similar
//! size into one, dropping the versions that a newer table hides.
//!
//! Tables are listed newest first and entries carry no sequence number, so only
//! neighbours may be merged and the result takes their place. A tombstone can be
//! dropped only when the oldest table is among the inputs: below any other table
//! there may still be a value that it hides.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::tree::{LiveTable, NewTable, Tree, remove_gradually, table_path};
use crate::{Entry, Result};

/// How often the compaction thread looks again for a reader that still holds a
/// table it has replaced.
const READER_POLL: Duration = Duration::from_millis(1);

/// When the compaction thread has work, and who waits for it.
#[derive(Debug)]
pub(crate) struct Schedule {
    due: Mutex<Due>,
    changed: Condvar,
    stopping: AtomicBool,
}

#[derive(Debug)]
struct Due {
    /// The tables have changed since the thread last looked at them.
    pending: bool,
    running: bool,
    /// Something failed in the background: nothing more will change.
    failed: bool,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            // The tables that the store opened with may already need merging.
            due: Mutex::new(Due {
                pending: true,
                running: false,
                failed: false,
            }),
            changed: Condvar::new(),
            stopping: AtomicBool::new(false),
        }
    }
}

impl Schedule {
    fn due(&self) -> MutexGuard<'_, Due> {
        self.due.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, due: MutexGuard<'a, Due>) -> MutexGuard<'a, Due> {
        self.changed
            .wait(due)
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn notify(&self, change: impl FnOnce(&mut Due)) {
        change(&mut self.due());
        self.changed.notify_all();
    }

    /// Wakes whoever waits for a shorter list, and the thread itself if a flush
    /// made the list longer.
    pub(crate) fn tables_changed(&self, flushed: bool) {
        self.notify(|due| due.pending |= flushed);
    }

    pub(crate) fn failed(&self) {
        self.notify(|due| due.failed = true);
    }

    pub(crate) fn stop(&self) {
        self.notify(|_| self.stopping.store(true, Ordering::Release));
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Waits for `full` to be false and says how long that took, if it had to
    /// wait.
    pub(crate) fn wait_while(&self, full: impl Fn() -> bool) -> Option<Duration> {
        let mut due = self.due();
        if !full() {
            return None;
        }
        let started = Instant::now();
        // With the thread idle, nothing more would change.
        while full() && !due.failed && (due.pending || due.running) {
            due = self.wait(due);
        }
        Some(started.elapsed())
    }

    /// Waits until the thread has looked at the tables as they are and found
    /// nothing more to do.
    pub(crate) fn wait_idle(&self) {
        let mut due = self.due();
        while (due.pending || due.running) && !due.failed {
            due = self.wait(due);
        }
    }

    /// Waits for work. `false` means that the engine is closing.
    fn next(&self) -> bool {
        let mut due = self.due();
        while !due.pending && !self.stopping() {
            due = self.wait(due);
        }
        due.pending = false;
        due.running = true;
        !self.stopping()
    }

    fn idle(&self) {
        self.notify(|due| due.running = false);
    }
}

/// Which neighbours to merge, given the size of each table, newest first.
///
/// Nothing happens below `trigger` tables. From there on:
///
/// 1. If the newer tables together are as large as the oldest, everything is
///    merged. This is what keeps overwritten and deleted data from piling up:
///    the store stays within about twice its live data.
/// 2. Otherwise the newest run of at least `trigger` tables of similar size,
///    none more than twice the largest before it.
/// 3. Otherwise nothing, unless writes are about to stall at `stall` tables:
///    then the newest ones are merged, whatever their sizes.
fn pick(sizes: &[u64], trigger: usize, stall: usize) -> Option<Range<usize>> {
    let count = sizes.len();
    if count < trigger {
        return None;
    }
    let (oldest, newer) = sizes.split_last()?;
    if newer.iter().sum::<u64>() >= *oldest {
        return Some(0..count);
    }
    for start in 0..=count - trigger {
        let mut largest = sizes[start];
        let mut end = start + 1;
        while end < count && sizes[end] <= largest.saturating_mul(2) {
            largest = largest.max(sizes[end]);
            end += 1;
        }
        if end - start >= trigger {
            return Some(start..end);
        }
    }
    (count + 1 >= stall).then(|| 0..count - trigger + 2)
}

impl Tree {
    /// The compaction thread: after each flush, merges for as long as there is
    /// something to merge.
    pub(crate) fn run_compactions(&self, trigger: usize, stall: usize) {
        while self.schedule.next() {
            while !self.schedule.stopping() && self.log.check().is_ok() {
                let tables = Arc::clone(&self.state().tables);
                let sizes: Vec<u64> = tables.iter().map(|live| live.meta.bytes).collect();
                let Some(range) = pick(&sizes, trigger, stall) else {
                    break;
                };
                let oldest_included = range.end == tables.len();
                let inputs = tables[range].to_vec();
                drop(tables);
                if let Err(error) = self.compact(inputs, oldest_included) {
                    self.fail(error);
                }
            }
            self.schedule.idle();
        }
    }

    /// Replaces `inputs`, neighbours in the list, with their merge: table, then
    /// manifest, then the inputs go.
    fn compact(&self, inputs: Vec<Arc<LiveTable>>, drop_tombstones: bool) -> Result<()> {
        let started = Instant::now();
        let Some(output) = self.merge(&inputs, drop_tombstones)? else {
            return Ok(());
        };
        let output = output.map(Arc::new);

        let first = inputs[0].meta.number;
        let written = output.as_ref().map_or(0, |live| live.meta.bytes);
        self.install(None, |tables| {
            // Flushes may have added newer tables in front in the meantime.
            let at = tables
                .iter()
                .position(|live| live.meta.number == first)
                .unwrap_or(tables.len());
            let mut next = tables[..at].to_vec();
            next.extend(output);
            next.extend_from_slice(&tables[(at + inputs.len()).min(tables.len())..]);
            next
        })?;
        self.compactions.fetch_add(1, Ordering::Relaxed);
        self.compaction_read_bytes.fetch_add(
            inputs.iter().map(|live| live.meta.bytes).sum(),
            Ordering::Relaxed,
        );
        self.compaction_written_bytes
            .fetch_add(written, Ordering::Relaxed);
        self.compaction_nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.remove_replaced(inputs)
    }

    /// Writes the newest version of each key of `inputs`, newest first, to a
    /// table, or to none if nothing is left. `None` if the engine closed before
    /// the end: the unfinished table is deleted.
    fn merge(
        &self,
        inputs: &[Arc<LiveTable>],
        drop_tombstones: bool,
    ) -> Result<Option<Option<LiveTable>>> {
        let mut sources: Vec<_> = inputs.iter().map(|live| live.table.iter()).collect();
        let mut heads: Vec<Option<(Bytes, Entry)>> = Vec::with_capacity(sources.len());
        for source in &mut sources {
            heads.push(source.next().transpose()?);
        }
        let mut output = None;
        // The smallest key; `min_by_key` keeps the first of equals, the newest.
        while let Some(newest) = heads
            .iter()
            .enumerate()
            .filter_map(|(source, head)| head.as_ref().map(|(key, _)| (source, key)))
            .min_by_key(|&(_, key)| key)
            .map(|(source, _)| source)
        {
            if self.schedule.stopping() {
                return Ok(None);
            }
            let Some((key, entry)) = heads[newest].take() else {
                break;
            };
            heads[newest] = sources[newest].next().transpose()?;
            // The older tables are behind the newest: skip the key there.
            for (head, source) in heads.iter_mut().zip(&mut sources).skip(newest + 1) {
                if head.as_ref().is_some_and(|(found, _)| *found == key) {
                    *head = source.next().transpose()?;
                }
            }
            if drop_tombstones && entry == Entry::Tombstone {
                continue;
            }
            let new = match &mut output {
                Some(new) => new,
                none => none.insert(NewTable::create(self)?),
            };
            new.add(&key, &entry)?;
        }
        output.map(NewTable::finish).transpose().map(Some)
    }

    /// Deletes the files of tables that are out of the list, each once the last
    /// read that started before is done with it.
    fn remove_replaced(&self, tables: Vec<Arc<LiveTable>>) -> Result<()> {
        for table in tables {
            while Arc::strong_count(&table) > 1 {
                thread::sleep(READER_POLL);
            }
            remove_gradually(&table_path(self.dir(), table.meta.number))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_merged_below_the_trigger() {
        assert_eq!(pick(&[], 4, 12), None);
        assert_eq!(pick(&[10, 10, 10], 4, 12), None);
    }

    #[test]
    fn everything_is_merged_once_the_newer_tables_reach_the_oldest() {
        assert_eq!(pick(&[10, 10, 10, 10], 4, 12), Some(0..4));
        assert_eq!(pick(&[10, 10, 10, 30], 4, 12), Some(0..4));
    }

    #[test]
    fn tables_of_similar_size_are_merged_and_larger_ones_left() {
        assert_eq!(pick(&[10, 11, 9, 10, 1000], 4, 12), Some(0..4));
        assert_eq!(pick(&[10, 10, 10, 100, 1000], 4, 12), None);
        // A small newest table does not hide the run behind it.
        assert_eq!(pick(&[1, 40, 40, 40, 40, 1000], 4, 12), Some(1..5));
    }

    #[test]
    fn a_list_about_to_stall_always_gets_shorter() {
        let sizes = [
            1, 4, 16, 64, 256, 1024, 4096, 16384, 65536, 262144, 2_000_000,
        ];
        assert_eq!(pick(&sizes, 4, 12), Some(0..9));
        assert_eq!(pick(&sizes[1..], 4, 12), None);
    }
}
