//! Workspace-local HTTP/1.1 client (ADR-0014): HTTPS only, port 443, no
//! redirects (ADR-0026 §4), bounded heads and bodies. Blocking: every
//! request runs on the caller's thread, over `std::net` and synchronous
//! rustls.
//!
//! **Deadlines.** A request has four phases, each with one deadline set when
//! the phase starts ([`Timeouts`]): connect (DNS plus TCP, the lookup on a
//! helper thread so it is bounded too), TLS handshake, headers (the request
//! write plus the response head) and body. A deadline bounds the whole phase,
//! not each read, so a peer dripping bytes cannot stretch it.
//!
//! **Aborting.** A client given an [`AbortHandle`] (`with_abort`) can have
//! its request in flight ended from another thread, and every later one
//! refused, with [`Error::Aborted`]. Only DNS and TCP connect cannot be
//! interrupted; they end at the connect deadline.
//!
//! **The closed destination set.** This crate can reach exactly three
//! hosts, all `&'static str` in [`host`](crate::Bucket): the two NEXRAD
//! buckets ([`Bucket::Chunks`], [`Bucket::Archive`]) through [`S3Client`],
//! and the Aviation Weather Center ([`AWC_HOST`]) through [`AwcClient`]
//! (ADR-0035, which amends ADR-0014's S3-only scope). No public item takes
//! a hostname, and none is built from configuration or network data, so the
//! complete list of network destinations is auditable from this crate alone.

mod abort;
mod config;
mod connection;
mod encode;
mod error;
mod host;
mod request;
mod resolve;
mod session;
mod test_server;
mod tls;

/// Public only so the out-of-workspace fuzz target (`fuzz/fuzz_targets/parse_response.rs`)
/// can reach `parse_head` directly. Not part of the crate's supported API.
#[doc(hidden)]
pub mod response;

use bytes::Bytes;

use session::{Session, TlsDial};

pub use abort::AbortHandle;
pub use config::{ClientConfig, Limits, Timeouts};
pub use error::{Error, Phase};
pub use host::{Bucket, AWC_HOST};
pub use request::{MAX_METAR_HOURS, MAX_METAR_IDS};

pub struct S3Client {
    session: Session<TlsDial>,
}

impl S3Client {
    /// Infallible: `Bucket` is a closed set of two compile-time-constant
    /// hostnames, so there is nothing left to validate at construction
    /// (ADR-0026 §2).
    pub fn new(bucket: Bucket) -> Self {
        Self::with_config(bucket, ClientConfig::default())
    }

    pub fn with_config(bucket: Bucket, cfg: ClientConfig) -> Self {
        Self { session: Session::new(TlsDial::new(bucket.host()), cfg) }
    }

    /// Makes `abort` end this client's requests (see [`AbortHandle`]).
    pub fn with_abort(mut self, abort: AbortHandle) -> Self {
        self.session = self.session.with_abort(abort);
        self
    }

    pub fn list_prefix(
        &mut self,
        prefix: &str,
        start_after: Option<&str>,
        continuation_token: Option<&str>,
        delimiter: Option<&str>,
    ) -> Result<Bytes, Error> {
        let path = request::list_query(prefix, start_after, continuation_token, delimiter)?;
        self.session.send(&path)
    }

    pub fn get_object(&mut self, key: &str) -> Result<Bytes, Error> {
        let path = request::object_path(key)?;
        self.session.send(&path)
    }
}

/// The surface-observation client (ADR-0035, design/surface-obs.md D-2).
/// No constructor argument names a host: it can only ever reach
/// [`AWC_HOST`], and the only request it can make is one METAR query.
pub struct AwcClient {
    session: Session<TlsDial>,
}

impl AwcClient {
    pub fn new() -> Self {
        Self::with_config(ClientConfig::obs())
    }

    pub fn with_config(cfg: ClientConfig) -> Self {
        Self { session: Session::new(TlsDial::new(AWC_HOST), cfg) }
    }

    /// Makes `abort` end this client's requests (see [`AbortHandle`]).
    pub fn with_abort(mut self, abort: AbortHandle) -> Self {
        self.session = self.session.with_abort(abort);
        self
    }

    /// Raw METAR text for `ids` over the last `hours` hours, one report per
    /// line. A 204 ("valid request, no data") is an empty `Ok`. Every id
    /// must be 3–6 characters of `[A-Z0-9]`, 1..=[`MAX_METAR_IDS`] of them,
    /// and `hours` in 1..=[`MAX_METAR_HOURS`] — anything else is
    /// `Error::InvalidInput` before a byte is sent.
    pub fn metar(&mut self, ids: &[&str], hours: u8) -> Result<Bytes, Error> {
        let path = request::metar_query(ids, hours)?;
        self.session.send(&path)
    }
}

impl Default for AwcClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    //! The METAR request through the shared `Session` against the loopback
    //! server (H-1…H-9): `AwcClient::metar` is `metar_query` + `send`, so this
    //! is the same code path with a plaintext dialler.
    use std::time::Duration;

    use super::session::test_dial::PlainDial;
    use super::*;
    use crate::test_server::{Action, TestServer};

    fn session(server: &TestServer, cfg: ClientConfig) -> Session<PlainDial> {
        Session::new(PlainDial { host: AWC_HOST, addr: server.addr }, cfg)
    }

    fn response(head: &str, body: &[u8]) -> Vec<u8> {
        let mut r = head.as_bytes().to_vec();
        r.extend_from_slice(body);
        r
    }

    fn ok(body: &[u8]) -> Vec<u8> {
        response(&format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()), body)
    }

    fn fetch(s: &mut Session<PlainDial>) -> Result<Bytes, Error> {
        s.send(&request::metar_query(&["KDOV", "KILG"], 1).unwrap())
    }

    const BODY: &[u8] = b"METAR KDOV 280055Z AUTO 23011KT 10SM SCT075 08/02 A2959\nMETAR KILG 280051Z AUTO 23009KT 10SM OVC050 08/02 A2958\n";

    #[test]
    fn golden_request_line_and_headers() {
        let server = TestServer::start(vec![vec![vec![Action::Write(ok(BODY))]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert_eq!(&fetch(&mut s).unwrap()[..], BODY);
        let req = String::from_utf8(server.requests()[0].clone()).unwrap();
        assert_eq!(
            req,
            format!(
                "GET /api/data/metar?ids=KDOV%2CKILG&format=raw&hours=1 HTTP/1.1\r\n\
                 Host: aviationweather.gov\r\n\
                 User-Agent: radar-workstation/{}\r\n\
                 Accept: */*\r\n\
                 Connection: keep-alive\r\n\
                 \r\n",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    #[test]
    fn chunked_body() {
        let resp = response("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n", b"6\r\nMETAR \r\n4\r\nKDOV\r\n0\r\n\r\n");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert_eq!(&fetch(&mut s).unwrap()[..], b"METAR KDOV");
    }

    #[test]
    fn no_content_is_an_empty_ok() {
        let server = TestServer::start(vec![vec![vec![Action::Write(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec())]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert!(fetch(&mut s).unwrap().is_empty());
    }

    #[test]
    fn a_redirect_is_never_followed() {
        let resp = b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://evil.example/\r\nContent-Length: 0\r\n\r\n".to_vec();
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]], vec![vec![Action::Write(ok(BODY))]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s), Err(Error::Http { status: 301 })));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(server.accept_count(), 1, "no second connection for the Location");
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn server_error_is_an_http_error() {
        let resp = response("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\n", b"busy");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s), Err(Error::Http { status: 503 })));
    }

    #[test]
    fn a_body_over_the_cap_is_rejected() {
        let big = vec![b'M'; 2 * 1024 * 1024 + 1];
        let server = TestServer::start(vec![vec![vec![Action::Write(ok(&big))]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s), Err(Error::BodyTooLarge { .. })));
    }

    #[test]
    fn slow_headers_time_out() {
        let server = TestServer::start(vec![vec![vec![Action::StallThenClose(Duration::from_secs(5))]]]);
        let mut cfg = ClientConfig::obs();
        cfg.timeouts.response_headers = Duration::from_millis(200);
        let mut s = session(&server, cfg);
        assert!(matches!(fetch(&mut s), Err(Error::Timeout { phase: Phase::Headers })));
    }

    #[test]
    fn a_reused_connection_that_closes_is_retried_once() {
        let server = TestServer::start(vec![
            vec![vec![Action::Write(ok(BODY)), Action::Close]],
            vec![vec![Action::Write(ok(b"second"))]],
        ])
        ;
        let mut s = session(&server, ClientConfig::obs());
        assert_eq!(&fetch(&mut s).unwrap()[..], BODY);
        assert_eq!(&fetch(&mut s).unwrap()[..], b"second");
        assert_eq!(server.accept_count(), 2);
    }

    #[test]
    fn a_gzip_response_is_a_protocol_error_never_decompressed() {
        let resp = response("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n", b"\x1f\x8b");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]);
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s), Err(Error::Protocol(_))));
    }

    // --- aborting (R-3) ---

    const ABORT_WITHIN: Duration = Duration::from_millis(200);

    /// Aborts `handle` from another thread `after` from now.
    fn abort_after(handle: &AbortHandle, after: Duration) -> std::thread::JoinHandle<()> {
        let handle = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            handle.abort();
        })
    }

    #[test]
    fn abort_during_a_stalled_head_read_returns_aborted_promptly() {
        let server = TestServer::start(vec![vec![vec![Action::StallThenClose(Duration::from_secs(5))]]]);
        let handle = AbortHandle::new();
        let mut s = session(&server, ClientConfig::obs()).with_abort(handle.clone());
        let aborter = abort_after(&handle, Duration::from_millis(50));
        let start = std::time::Instant::now();
        assert!(matches!(fetch(&mut s), Err(Error::Aborted)));
        assert!(start.elapsed() < Duration::from_millis(50) + ABORT_WITHIN, "{:?}", start.elapsed());
        aborter.join().unwrap();
    }

    #[test]
    fn abort_before_send_sends_nothing() {
        let server = TestServer::start(vec![vec![vec![Action::Write(ok(BODY))]]]);
        let handle = AbortHandle::new();
        let mut s = session(&server, ClientConfig::obs()).with_abort(handle.clone());
        handle.abort();
        assert!(matches!(fetch(&mut s), Err(Error::Aborted)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(server.accept_count(), 0, "no connection was opened");
    }

    #[test]
    fn abort_is_sticky() {
        let server = TestServer::start(vec![vec![vec![Action::Write(ok(BODY))], vec![Action::Write(ok(BODY))]]]);
        let handle = AbortHandle::new();
        let mut s = session(&server, ClientConfig::obs()).with_abort(handle.clone());
        assert_eq!(&fetch(&mut s).unwrap()[..], BODY);
        handle.abort();
        assert!(handle.is_aborted() && handle.clone().is_aborted());
        assert!(matches!(fetch(&mut s), Err(Error::Aborted)));
        assert!(matches!(fetch(&mut s), Err(Error::Aborted)));
        // The abort's shutdown reaches the server as an EOF, which it records
        // as an empty request.
        let sent: Vec<_> = server.requests().into_iter().filter(|r| !r.is_empty()).collect();
        assert_eq!(sent.len(), 1, "nothing sent after the abort");
    }

    #[test]
    fn abort_interrupts_the_fresh_connection_a_closed_empty_retry_opened() {
        let server = TestServer::start(vec![
            vec![vec![Action::Write(ok(BODY)), Action::Close]],
            vec![vec![Action::StallThenClose(Duration::from_secs(5))]],
        ]);
        let handle = AbortHandle::new();
        let mut s = session(&server, ClientConfig::obs()).with_abort(handle.clone());
        assert_eq!(&fetch(&mut s).unwrap()[..], BODY);

        let aborter = abort_after(&handle, Duration::from_millis(100));
        let start = std::time::Instant::now();
        assert!(matches!(fetch(&mut s), Err(Error::Aborted)));
        assert!(start.elapsed() < Duration::from_millis(100) + ABORT_WITHIN, "{:?}", start.elapsed());
        assert_eq!(server.accept_count(), 2, "the retry did open a second connection");
        aborter.join().unwrap();
    }

    #[test]
    fn obs_config_bounds_the_body_at_two_megabytes() {
        let cfg = ClientConfig::obs();
        assert_eq!(cfg.limits.max_body_bytes, 2 * 1024 * 1024);
        assert_eq!(cfg.timeouts.body, Duration::from_secs(15));
        assert_eq!(cfg.timeouts.connect, Duration::from_secs(5));
    }
}
