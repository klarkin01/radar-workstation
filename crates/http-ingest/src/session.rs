//! One keep-alive connection to one fixed host, plus the connect / retry
//! rule every client in this crate follows (ADR-0014, erratum item 16).
//! Moved out of `S3Client` unchanged so `AwcClient` can wrap the same logic
//! instead of a second copy of it (DRY).
//!
//! Generic over how a connection is dialled: production only ever builds
//! [`TlsDial`] (port 443, webpki roots, the host fixed at compile time by the
//! caller). `#[cfg(test)]` builds a plaintext loopback dialler so the retry
//! rule is exercised offline — the same seam `Connection` already has.

use std::sync::Arc;

use bytes::Bytes;

use crate::abort::AbortHandle;
use crate::config::ClientConfig;
use crate::connection::{Attempt, Connection, TlsStream, Transport};
use crate::error::Error;
use crate::request;
use crate::resolve::Resolver;
use crate::tls;

/// How a [`Session`] opens a fresh connection.
pub(crate) trait Dial {
    type Stream: Transport + Send;
    /// The `Host:` header value. Always a compile-time-constant hostname in
    /// production (`Bucket::host`, `AWC_HOST`).
    fn host(&self) -> &'static str;
    /// A new connection, armed in `abort`.
    fn dial(&self, cfg: &ClientConfig, abort: &AbortHandle) -> Result<Connection<Self::Stream>, Error>;
}

/// HTTPS on port 443 to a `&'static str` host — the only production dialler.
pub(crate) struct TlsDial {
    host: &'static str,
    /// Shared across reconnects so rustls' session cache survives a dropped
    /// connection — the whole mechanism behind session resumption.
    tls: Arc<rustls::ClientConfig>,
    resolver: Resolver,
}

impl TlsDial {
    pub(crate) fn new(host: &'static str) -> Self {
        Self { host, tls: tls::build_config(), resolver: Resolver::new() }
    }
}

impl Dial for TlsDial {
    type Stream = TlsStream;

    fn host(&self) -> &'static str {
        self.host
    }

    fn dial(&self, cfg: &ClientConfig, abort: &AbortHandle) -> Result<Connection<Self::Stream>, Error> {
        Connection::connect(self.host, &self.resolver, &self.tls, cfg, abort)
    }
}

pub(crate) struct Session<D: Dial> {
    dial: D,
    cfg: ClientConfig,
    conn: Option<Connection<D::Stream>>,
    abort: AbortHandle,
}

impl<D: Dial> Session<D> {
    /// A session with a private [`AbortHandle`] that nobody can abort.
    pub(crate) fn new(dial: D, cfg: ClientConfig) -> Self {
        Self { dial, cfg, conn: None, abort: AbortHandle::new() }
    }

    /// Replaces the session's abort handle with `abort`.
    pub(crate) fn with_abort(mut self, abort: AbortHandle) -> Self {
        self.abort = abort;
        self
    }

    /// One `GET path_and_query` (already percent-encoded). Redirects are
    /// never followed: a 3xx is `Error::Http` like any other non-2xx
    /// (ADR-0026 §4). Once the abort handle is aborted, this fails with
    /// `Error::Aborted` without sending anything, and any failure seen while
    /// aborted is `Error::Aborted` too: an abort is not a network fault.
    pub(crate) fn send(&mut self, path_and_query: &str) -> Result<Bytes, Error> {
        if self.abort.is_aborted() {
            return Err(Error::Aborted);
        }
        match self.send_unless_aborted(path_and_query) {
            Err(_) if self.abort.is_aborted() => {
                self.conn = None;
                Err(Error::Aborted)
            }
            outcome => outcome,
        }
    }

    fn send_unless_aborted(&mut self, path_and_query: &str) -> Result<Bytes, Error> {
        let req = request::format_request(self.dial.host(), path_and_query);

        let reused = self.conn.is_some();
        if !reused {
            self.redial()?;
        }

        match self.attempt(&req) {
            Attempt::Success(bytes) => Ok(bytes),
            Attempt::Failed(e) => Err(e),
            // Retry exactly once, on a fresh connection, and only when the
            // connection that failed was reused rather than freshly opened
            // (see docs/archive/plans/0014-http-ingest-implementation.md §1.1). A
            // reused connection closing before any response byte means the
            // server never processed the request, so this cannot double-deliver.
            Attempt::ClosedEmpty if reused => {
                self.redial()?;
                match self.attempt(&req) {
                    Attempt::Success(bytes) => Ok(bytes),
                    Attempt::Failed(e) => Err(e),
                    Attempt::ClosedEmpty => Err(Error::Closed),
                }
            }
            Attempt::ClosedEmpty => Err(Error::Closed),
        }
    }

    /// Opens a fresh connection, unless the session has been aborted.
    fn redial(&mut self) -> Result<(), Error> {
        if self.abort.is_aborted() {
            return Err(Error::Aborted);
        }
        self.conn = Some(self.dial.dial(&self.cfg, &self.abort)?);
        Ok(())
    }

    fn attempt(&mut self, req: &[u8]) -> Attempt {
        let conn = self.conn.as_mut().expect("connection established by caller");
        let outcome = conn.round_trip(req, &self.cfg.limits, &self.cfg.timeouts);
        if !conn.reusable {
            self.conn = None;
        }
        outcome
    }
}

#[cfg(test)]
pub(crate) mod test_dial {
    use std::net::TcpStream;

    use super::*;

    /// Plaintext loopback dialler for `#[cfg(test)]` only. `host` is what
    /// the request's `Host:` header says; `addr` is where it really goes.
    pub(crate) struct PlainDial {
        pub(crate) host: &'static str,
        pub(crate) addr: std::net::SocketAddr,
    }

    impl Dial for PlainDial {
        type Stream = TcpStream;

        fn host(&self) -> &'static str {
            self.host
        }

        fn dial(&self, cfg: &ClientConfig, abort: &AbortHandle) -> Result<Connection<TcpStream>, Error> {
            Connection::connect_plaintext(self.addr, cfg, abort)
        }
    }
}
