pub mod backfill;
#[cfg(test)]
mod fake_store;
pub mod s3_poll;
pub mod store;
pub mod volume_seq;

use std::ops::ControlFlow;
use std::time::Instant;

use bytes::Bytes;

use crate::chunk::ChunkKind;

/// Raw bytes of a single NEXRAD chunk together with its identified type.
/// Produced by the S3 poller and consumed by the volume assembly state machine.
pub struct ChunkEnvelope {
    pub kind: ChunkKind,
    pub raw_bytes: Bytes,
}

/// Where the live poller hands its chunks (`S3Poller::run`), one at a time,
/// each as soon as its GET returns and before the next key is fetched. In
/// production this is the chain itself (`pipeline::chain`), called on the
/// poller's own thread, so the poller fetches nothing more until the chunk it
/// handed over has been decoded, gridded and applied: backpressure by
/// construction (ADR-0018 §3.5).
pub trait ChunkSink {
    /// One chunk, in key order. The poller's key cursor moves past it only
    /// after this returns. `Break` stops the poller.
    fn chunk(&mut self, envelope: ChunkEnvelope) -> ControlFlow<()>;
    /// Called once per poll, chunks or not, so time-driven work (the
    /// assembly watchdog) still runs while no chunk arrives.
    fn idle(&mut self, now: Instant);
}
