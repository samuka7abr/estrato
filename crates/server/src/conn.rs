//! One client connection. Stage 2 task.
//!
//! Replies leave in request order. The writes of a pipeline are submitted
//! together, and a read waits for the writes before it, so a client always
//! reads its own writes.
