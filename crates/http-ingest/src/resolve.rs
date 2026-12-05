//! DNS for the dialler, bounded by the connect deadline (DEC-5 of
//! `design/tokio-removal-plan.md`). `getaddrinfo` cannot be cancelled, so
//! each lookup runs on a detached `http-dns` thread and the dialler waits for
//! it only until its deadline. A lookup that outlives the deadline is not
//! abandoned: the next dial waits on the same lookup instead of starting
//! another. A resolver that hangs therefore costs at most one parked thread
//! per client, never a growing number.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Instant;

use crate::error::{Error, Phase};

type Lookup = fn(&'static str) -> io::Result<Vec<SocketAddr>>;
type Pending = Receiver<io::Result<Vec<SocketAddr>>>;

pub(crate) struct Resolver {
    lookup: Lookup,
    /// The lookup still running after an earlier dial's deadline passed.
    pending: Mutex<Option<Pending>>,
}

/// The production lookup: every address of `host` on port 443.
fn system_lookup(host: &'static str) -> io::Result<Vec<SocketAddr>> {
    (host, 443).to_socket_addrs().map(Iterator::collect)
}

impl Resolver {
    pub(crate) fn new() -> Self {
        Self::with_lookup(system_lookup)
    }

    fn with_lookup(lookup: Lookup) -> Self {
        Self { lookup, pending: Mutex::new(None) }
    }

    /// `host`'s addresses, or `Timeout { phase: Connect }` once `deadline`
    /// passes.
    pub(crate) fn resolve(&self, host: &'static str, deadline: Instant) -> Result<Vec<SocketAddr>, Error> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let rx = match pending.take() {
            Some(rx) => rx,
            None => self.spawn(host)?,
        };
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(addrs)) => Ok(addrs),
            Ok(Err(e)) => Err(Error::Connect(e)),
            Err(RecvTimeoutError::Timeout) => {
                *pending = Some(rx);
                Err(Error::Timeout { phase: Phase::Connect })
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(Error::Connect(io::Error::other("the DNS lookup ended without a result")))
            }
        }
    }

    fn spawn(&self, host: &'static str) -> Result<Pending, Error> {
        let (tx, rx) = mpsc::channel();
        let lookup = self.lookup;
        thread::Builder::new()
            .name("http-dns".to_owned())
            .spawn(move || {
                // The dialler may have stopped waiting; then nobody wants it.
                let _ = tx.send(lookup(host));
            })
            .map_err(Error::Connect)?;
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    const LOOKUP_TAKES: Duration = Duration::from_millis(300);
    static SLOW_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

    fn answer() -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 443))
    }

    fn slow_lookup(_host: &'static str) -> io::Result<Vec<SocketAddr>> {
        SLOW_LOOKUPS.fetch_add(1, Ordering::SeqCst);
        thread::sleep(LOOKUP_TAKES);
        Ok(vec![answer()])
    }

    fn failing_lookup(_host: &'static str) -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no such host"))
    }

    #[test]
    fn a_slow_lookup_times_out_and_the_next_dial_waits_on_it_instead_of_starting_another() {
        let resolver = Resolver::with_lookup(slow_lookup);
        let start = Instant::now();
        let first = resolver.resolve("example.invalid", start + Duration::from_millis(100));
        assert!(matches!(first, Err(Error::Timeout { phase: Phase::Connect })), "{first:?}");
        assert!(start.elapsed() < LOOKUP_TAKES, "{:?}", start.elapsed());

        let second = resolver.resolve("example.invalid", Instant::now() + Duration::from_millis(50));
        assert!(matches!(second, Err(Error::Timeout { phase: Phase::Connect })), "{second:?}");
        assert_eq!(SLOW_LOOKUPS.load(Ordering::SeqCst), 1, "no second lookup while the first is pending");

        thread::sleep(LOOKUP_TAKES);
        let third = resolver.resolve("example.invalid", Instant::now() + Duration::from_secs(5));
        assert_eq!(third.unwrap(), vec![answer()], "the pending lookup's result");
        assert_eq!(SLOW_LOOKUPS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_lookup_is_a_connect_error() {
        let resolver = Resolver::with_lookup(failing_lookup);
        let outcome = resolver.resolve("example.invalid", Instant::now() + Duration::from_secs(5));
        assert!(matches!(outcome, Err(Error::Connect(_))), "{outcome:?}");
    }
}
