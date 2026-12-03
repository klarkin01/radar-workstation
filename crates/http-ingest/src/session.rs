//! One keep-alive connection to one fixed host, plus the connect / retry
//! rule every client in this crate follows (design/surface-obs.md SO-01).
//! Moved out of `S3Client` unchanged so `AwcClient` can wrap the same logic
//! instead of a second copy of it (DRY).
//!
//! Generic over how a connection is dialled: production only ever builds
//! [`TlsDial`] (port 443, webpki roots, the host fixed at compile time by the
//! caller). `#[cfg(test)]` builds a plaintext loopback dialler so the retry
//! rule is exercised offline — the same seam `Connection` already has.

use std::future::Future;
use std::sync::Arc;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::config::ClientConfig;
use crate::connection::{Attempt, Connection};
use crate::error::Error;
use crate::request;
use crate::tls;

/// How a [`Session`] opens a fresh connection.
pub(crate) trait Dial {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send;
    /// The `Host:` header value. Always a compile-time-constant hostname in
    /// production (`Bucket::host`, `AWC_HOST`).
    fn host(&self) -> &'static str;
    fn dial(&self, cfg: &ClientConfig) -> impl Future<Output = Result<Connection<Self::Stream>, Error>> + Send;
}

/// HTTPS on port 443 to a `&'static str` host — the only production dialler.
pub(crate) struct TlsDial {
    host: &'static str,
    /// Shared across reconnects so rustls' session cache survives a dropped
    /// connection — the whole mechanism behind session resumption.
    tls: Arc<rustls::ClientConfig>,
}

impl TlsDial {
    pub(crate) fn new(host: &'static str) -> Self {
        Self { host, tls: tls::build_config() }
    }
}

impl Dial for TlsDial {
    type Stream = TlsStream<TcpStream>;

    fn host(&self) -> &'static str {
        self.host
    }

    fn dial(&self, cfg: &ClientConfig) -> impl Future<Output = Result<Connection<Self::Stream>, Error>> + Send {
        Connection::connect(self.host, &self.tls, cfg)
    }
}

pub(crate) struct Session<D: Dial> {
    dial: D,
    cfg: ClientConfig,
    conn: Option<Connection<D::Stream>>,
}

impl<D: Dial> Session<D> {
    pub(crate) fn new(dial: D, cfg: ClientConfig) -> Self {
        Self { dial, cfg, conn: None }
    }

    /// One `GET path_and_query` (already percent-encoded). Redirects are
    /// never followed: a 3xx is `Error::Http` like any other non-2xx
    /// (ADR-0026 §4).
    pub(crate) async fn send(&mut self, path_and_query: &str) -> Result<Bytes, Error> {
        let req = request::format_request(self.dial.host(), path_and_query);

        let reused = self.conn.is_some();
        if self.conn.is_none() {
            self.conn = Some(self.dial.dial(&self.cfg).await?);
        }

        match self.attempt(&req).await {
            Attempt::Success(bytes) => Ok(bytes),
            Attempt::Failed(e) => Err(e),
            // Retry exactly once, on a fresh connection, and only when the
            // connection that failed was reused rather than freshly opened
            // (see docs/plans/0014-http-ingest-implementation.md §1.1). A
            // reused connection closing before any response byte means the
            // server never processed the request, so this cannot double-deliver.
            Attempt::ClosedEmpty if reused => {
                self.conn = Some(self.dial.dial(&self.cfg).await?);
                match self.attempt(&req).await {
                    Attempt::Success(bytes) => Ok(bytes),
                    Attempt::Failed(e) => Err(e),
                    Attempt::ClosedEmpty => Err(Error::Closed),
                }
            }
            Attempt::ClosedEmpty => Err(Error::Closed),
        }
    }

    async fn attempt(&mut self, req: &[u8]) -> Attempt {
        let conn = self.conn.as_mut().expect("connection established by caller");
        let outcome = conn.round_trip(req, &self.cfg.limits, &self.cfg.timeouts).await;
        if !conn.reusable {
            self.conn = None;
        }
        outcome
    }
}

#[cfg(test)]
pub(crate) mod test_dial {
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

        fn dial(&self, cfg: &ClientConfig) -> impl Future<Output = Result<Connection<TcpStream>, Error>> + Send {
            Connection::connect_plaintext(self.addr, cfg)
        }
    }
}
