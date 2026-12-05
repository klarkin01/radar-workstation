//! Interrupting a request from another thread (R-3 of
//! `design/tokio-removal-plan.md`, DEC-2). A blocking socket read cannot be
//! cancelled, but it can be ended: shutting the socket down makes the read
//! return at once. An [`AbortHandle`] holds a clone of the socket its client
//! is using, and [`AbortHandle::abort`] shuts that socket down.
//!
//! The caller creates the handle and gives a clone to the client
//! (`S3Client::with_abort`, `AwcClient::with_abort`), so this crate knows
//! nothing about how the caller decides to stop. One handle serves one client
//! at a time. A client built without one gets a private handle that nobody
//! can abort.
//!
//! The handle keeps the socket it was last armed with until the next
//! connection replaces it, so at most one closed connection per handle stays
//! open a little longer than it needs to.

use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::error::Error;

/// Aborts the current and every later request of the clients it was given
/// to. `Clone`: every clone aborts the same requests. Aborting is permanent.
#[derive(Debug, Clone, Default)]
pub struct AbortHandle(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    aborted: AtomicBool,
    /// A clone of the socket the client is using, if it has one open.
    socket: Mutex<Option<TcpStream>>,
}

impl AbortHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ends the request in flight, if any, and makes every later request
    /// fail with [`Error::Aborted`] before it sends anything.
    pub fn abort(&self) {
        self.0.aborted.store(true, Ordering::SeqCst);
        if let Some(socket) = self.socket().as_ref() {
            // Already closed by the peer, or never fully open: either way
            // there is nothing left to interrupt.
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.0.aborted.load(Ordering::SeqCst)
    }

    /// Makes `tcp` the socket [`Self::abort`] shuts down. The flag is checked
    /// under the same lock `abort` takes after setting it, which closes the
    /// race with a reconnect: either `abort` finds this socket, or this finds
    /// the flag and refuses the connection.
    pub(crate) fn arm(&self, tcp: &TcpStream) -> Result<(), Error> {
        let mut socket = self.socket();
        if self.is_aborted() {
            return Err(Error::Aborted);
        }
        *socket = Some(tcp.try_clone().map_err(Error::Connect)?);
        Ok(())
    }

    fn socket(&self) -> MutexGuard<'_, Option<TcpStream>> {
        self.0.socket.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
