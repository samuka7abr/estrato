//! Latency histograms. Each connection records alone; only the per second
//! timeline is shared, and it is touched once a second.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hdrhistogram::Histogram;

use crate::report::{Latency, Sample, SendDelay};
use crate::resp::Answer;

/// Latencies above this are recorded as this.
const MAX_LATENCY_US: u64 = 3_600_000_000;

fn histogram(significant_digits: u8) -> Histogram<u64> {
    Histogram::new_with_bounds(1, MAX_LATENCY_US, significant_digits)
        .expect("constant histogram bounds are valid")
}

/// One histogram per sample of the measured time.
pub type Timeline = Arc<Mutex<Vec<Option<Histogram<u64>>>>>;

/// Only requests due inside the window count.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub start: Instant,
    /// `None` for a load, which ends with its last key.
    pub end: Option<Instant>,
    /// Width of each timeline sample, at least 1.
    pub sample_secs: u64,
}

impl Window {
    fn contains(&self, due: Instant) -> bool {
        due >= self.start && self.end.is_none_or(|end| due < end)
    }
}

#[derive(Debug)]
pub struct Recorder {
    window: Window,
    total: Histogram<u64>,
    send_delay: Histogram<u64>,
    /// Time this thread spent moving data, out of `active`.
    pub busy: Duration,
    pub active: Duration,
    operations: u64,
    errors: u64,
    misses: u64,
    last_reply: Instant,
    sample: usize,
    current: Histogram<u64>,
    timeline: Timeline,
}

impl Recorder {
    pub fn new(window: Window, timeline: Timeline) -> Self {
        Self {
            window,
            total: histogram(3),
            send_delay: histogram(2),
            busy: Duration::ZERO,
            active: Duration::ZERO,
            operations: 0,
            errors: 0,
            misses: 0,
            last_reply: window.start,
            sample: 0,
            current: histogram(2),
            timeline,
        }
    }

    pub fn reply(&mut self, due: Instant, now: Instant, answer: Answer) {
        if !self.window.contains(due) {
            return;
        }
        self.last_reply = self.last_reply.max(now);
        match answer {
            Answer::Error => {
                self.errors += 1;
                return;
            }
            Answer::Miss => self.misses += 1,
            Answer::Ok => {}
        }
        self.operations += 1;
        let latency = now.saturating_duration_since(due).as_micros();
        let latency = u64::try_from(latency).unwrap_or(MAX_LATENCY_US);
        self.total.saturating_record(latency);

        let sample = ((due - self.window.start).as_secs() / self.window.sample_secs) as usize;
        if sample != self.sample {
            self.publish();
            self.sample = sample;
        }
        self.current.saturating_record(latency);
    }

    /// A request left `delay` after it was due, for no fault of the server.
    pub fn sent(&mut self, due: Instant, delay: Duration) {
        if self.window.contains(due) {
            let delay = u64::try_from(delay.as_micros()).unwrap_or(MAX_LATENCY_US);
            self.send_delay.saturating_record(delay);
        }
    }

    /// A request that was due and got no reply.
    pub fn lost(&mut self, due: Instant) {
        if self.window.contains(due) {
            self.errors += 1;
        }
    }

    pub fn lost_count(&mut self, requests: u64) {
        self.errors += requests;
    }

    fn publish(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let mut timeline = self.timeline.lock().unwrap_or_else(PoisonError::into_inner);
        if timeline.len() <= self.sample {
            timeline.resize(self.sample + 1, None);
        }
        timeline[self.sample]
            .get_or_insert_with(|| histogram(2))
            .add(&self.current)
            .expect("histograms with the same bounds");
        self.current.reset();
    }
}

/// The merge of all connections.
#[derive(Debug)]
pub struct Totals {
    total: Histogram<u64>,
    send_delay: Histogram<u64>,
    pub window_start: SystemTime,
    /// Of the busiest thread.
    pub busy_share: f64,
    pub operations: u64,
    pub errors: u64,
    pub misses: u64,
    /// From the start of the window to its last reply.
    pub span: Duration,
}

impl Totals {
    pub fn new() -> Self {
        Self {
            total: histogram(3),
            send_delay: histogram(2),
            window_start: UNIX_EPOCH,
            busy_share: 0.0,
            operations: 0,
            errors: 0,
            misses: 0,
            span: Duration::ZERO,
        }
    }

    pub fn add(&mut self, mut recorder: Recorder) {
        recorder.publish();
        self.total
            .add(&recorder.total)
            .expect("histograms with the same bounds");
        self.send_delay
            .add(&recorder.send_delay)
            .expect("histograms with the same bounds");
        if !recorder.active.is_zero() {
            let share = recorder.busy.as_secs_f64() / recorder.active.as_secs_f64();
            self.busy_share = self.busy_share.max(share.min(1.0));
        }
        self.operations += recorder.operations;
        self.errors += recorder.errors;
        self.misses += recorder.misses;
        self.span = self.span.max(recorder.last_reply - recorder.window.start);
    }

    /// `None` if no request had a due time to be late for.
    pub fn send_delay(&self) -> Option<SendDelay> {
        (!self.send_delay.is_empty()).then(|| SendDelay {
            p99: self.send_delay.value_at_quantile(0.99),
            max: self.send_delay.max(),
        })
    }

    pub fn latency(&self) -> Latency {
        Latency {
            p50: self.total.value_at_quantile(0.5),
            p99: self.total.value_at_quantile(0.99),
            p999: self.total.value_at_quantile(0.999),
            max: self.total.max(),
        }
    }
}

pub fn samples(timeline: &Timeline, sample_secs: u64) -> Vec<Sample> {
    let timeline = timeline.lock().unwrap_or_else(PoisonError::into_inner);
    timeline
        .iter()
        .enumerate()
        .map(|(index, histogram)| Sample {
            second: index as u64 * sample_secs,
            operations: histogram.as_ref().map_or(0, Histogram::len),
            p99_us: histogram.as_ref().map_or(0, |h| h.value_at_quantile(0.99)),
        })
        .collect()
}
