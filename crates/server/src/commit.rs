//! Group commit (ADR 0002). Stage 2 task.
//!
//! One thread owns writes. It takes every batch queued while the previous
//! `fsync` ran, joins them, calls `Engine::write` once and answers each caller.
//! The queue is bounded, so a stalled engine slows clients down instead of
//! growing memory.
