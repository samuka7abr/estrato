//! JSON report of one execution, stored under `bench/results/raw/`.

use serde::Serialize;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    /// `load`, `a`, `b`, `c` or `absent`.
    pub scenario: String,
    pub distribution: String,
    pub keys: u64,
    pub value_size: usize,
    pub connections: usize,
    /// 0 means closed loop.
    pub target_rate: u64,
    pub warmup_secs: u64,
    pub duration_secs: f64,
    pub seed: u64,
    pub started_at_unix: u64,
    pub operations: u64,
    pub errors: u64,
    /// Reads that found nothing.
    pub misses: u64,
    pub throughput_ops_s: f64,
    pub latency_us: Latency,
    /// Width of each timeline sample.
    pub sample_secs: u64,
    /// Latency over time, to line it up with compactions and ramps.
    pub timeline: Vec<Sample>,
}

#[derive(Debug, Serialize)]
pub struct Latency {
    pub p50: u64,
    pub p99: u64,
    pub p999: u64,
    pub max: u64,
}

#[derive(Debug, Serialize)]
pub struct Sample {
    /// Second of the measurement at which the sample starts.
    pub second: u64,
    pub operations: u64,
    pub p99_us: u64,
}
