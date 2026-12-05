//! The chain every chunk goes through: decode → assemble → compute → apply,
//! on the calling thread (R-5 of `design/tokio-removal-plan.md`). One
//! [`Chain`] per chunk source: the live unit drives it directly as the
//! poller's [`ChunkSink`], and backfill and the test seam drive it from a
//! channel through [`run_chain`]. Only the `Origin` given to the applier
//! differs between them.

use std::ops::ControlFlow;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::assembly::{self, AssemblyConfig, AssemblyEvent, VolumeAssembler, TICK_INTERVAL};
use crate::compute::{self, RetainedTilts, StateUpdate};
use crate::ingest::{ChunkEnvelope, ChunkSink};
use crate::rt::{self, Shutdown};
use crate::state::{AppState, Origin};

pub(crate) struct Chain<'a> {
    assembler: VolumeAssembler,
    retained: RetainedTilts,
    state: &'a AppState,
    origin: Origin,
    /// Counts every `VolumeClosed` applied. The backfill fetcher waits on it
    /// so it asks the ring for room only once the ring reflects the volume
    /// it last sent (ADR-0033).
    volumes_closed: Option<rt::Publisher<usize>>,
    /// When the assembly watchdog ([`VolumeAssembler::on_tick`]) runs next.
    next_tick: Instant,
}

impl<'a> Chain<'a> {
    pub(crate) fn new(state: &'a AppState, origin: Origin, volumes_closed: Option<rt::Publisher<usize>>) -> Self {
        Self {
            assembler: VolumeAssembler::new(AssemblyConfig::default()),
            retained: RetainedTilts::new(),
            state,
            origin,
            volumes_closed,
            next_tick: Instant::now() + TICK_INTERVAL,
        }
    }

    /// Decodes, assembles, grids and applies one chunk.
    pub(crate) fn feed(&mut self, envelope: ChunkEnvelope, now: Instant) {
        let events = assembly::decode_and_ingest(&mut self.assembler, envelope, now);
        self.apply(events);
    }

    /// Runs the assembly watchdog once [`TICK_INTERVAL`] has passed since it
    /// last ran.
    pub(crate) fn tick_if_due(&mut self, now: Instant) {
        if now >= self.next_tick {
            let events = self.assembler.on_tick(now);
            self.apply(events);
            self.next_tick = now + TICK_INTERVAL;
        }
    }

    /// How long until the watchdog is due.
    pub(crate) fn until_tick(&self, now: Instant) -> Duration {
        self.next_tick.saturating_duration_since(now)
    }

    /// Computes each event's updates and applies them to the ring, in order.
    fn apply(&mut self, events: Vec<AssemblyEvent>) {
        for event in events {
            for update in compute::handle_event(event, self.state, &mut self.retained) {
                let closed = matches!(update, StateUpdate::VolumeClosed { .. });
                self.state.apply_event_from(update, Instant::now(), self.origin);
                if let (true, Some(counter)) = (closed, &self.volumes_closed) {
                    counter.modify(|n| *n += 1);
                }
            }
        }
    }
}

/// The live unit: the poller hands each chunk straight to the chain on its
/// own thread, so it cannot poll again until the chain has caught up.
impl ChunkSink for Chain<'_> {
    fn chunk(&mut self, envelope: ChunkEnvelope) -> ControlFlow<()> {
        self.feed(envelope, Instant::now());
        ControlFlow::Continue(())
    }

    fn idle(&mut self, now: Instant) {
        self.tick_if_due(now);
    }
}

/// Feeds `chain` from `rx` until `rx` disconnects (and everything queued in
/// it has been fed) or shutdown. Shutdown is checked between chunks, so
/// chunks still queued at shutdown are dropped, not fed.
pub(crate) fn run_chain(rx: Receiver<ChunkEnvelope>, mut chain: Chain<'_>, shutdown: &Shutdown) {
    loop {
        if shutdown.is_set() {
            return;
        }
        match shutdown.recv(&rx, chain.until_tick(Instant::now())) {
            None | Some(Err(RecvTimeoutError::Disconnected)) => return,
            Some(Ok(envelope)) => {
                if shutdown.is_set() {
                    return;
                }
                chain.feed(envelope, Instant::now());
            }
            Some(Err(RecvTimeoutError::Timeout)) => {}
        }
        chain.tick_if_due(Instant::now());
    }
}
