//! Workspace-local HTTP/1.1 client (ADR-0014): HTTPS only, port 443, no
//! redirects (ADR-0026 §4), bounded heads and bodies, timeouts in four
//! phases.
//!
//! **The closed destination set.** This crate can reach exactly three
//! hosts, all `&'static str` in [`host`](crate::Bucket): the two NEXRAD
//! buckets ([`Bucket::Chunks`], [`Bucket::Archive`]) through [`S3Client`],
//! and the Aviation Weather Center ([`AWC_HOST`]) through [`AwcClient`]
//! (ADR-0035, which amends ADR-0014's S3-only scope). No public item takes
//! a hostname, and none is built from configuration or network data, so the
//! complete list of network destinations is auditable from this crate alone.

mod config;
mod connection;
mod encode;
mod error;
mod host;
mod request;
mod session;
mod test_server;
mod tls;

/// Public only so the out-of-workspace fuzz target (`fuzz/fuzz_targets/parse_response.rs`)
/// can reach `parse_head` directly. Not part of the crate's supported API.
#[doc(hidden)]
pub mod response;

use bytes::Bytes;

use session::{Session, TlsDial};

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

    pub async fn list_prefix(
        &mut self,
        prefix: &str,
        start_after: Option<&str>,
        continuation_token: Option<&str>,
        delimiter: Option<&str>,
    ) -> Result<Bytes, Error> {
        let path = request::list_query(prefix, start_after, continuation_token, delimiter)?;
        self.session.send(&path).await
    }

    pub async fn get_object(&mut self, key: &str) -> Result<Bytes, Error> {
        let path = request::object_path(key)?;
        self.session.send(&path).await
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

    /// Raw METAR text for `ids` over the last `hours` hours, one report per
    /// line. A 204 ("valid request, no data") is an empty `Ok`. Every id
    /// must be 3–6 characters of `[A-Z0-9]`, 1..=[`MAX_METAR_IDS`] of them,
    /// and `hours` in 1..=[`MAX_METAR_HOURS`] — anything else is
    /// `Error::InvalidInput` before a byte is sent.
    pub async fn metar(&mut self, ids: &[&str], hours: u8) -> Result<Bytes, Error> {
        let path = request::metar_query(ids, hours)?;
        self.session.send(&path).await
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

    async fn fetch(s: &mut Session<PlainDial>) -> Result<Bytes, Error> {
        s.send(&request::metar_query(&["KDOV", "KILG"], 1).unwrap()).await
    }

    const BODY: &[u8] = b"METAR KDOV 280055Z AUTO 23011KT 10SM SCT075 08/02 A2959\nMETAR KILG 280051Z AUTO 23009KT 10SM OVC050 08/02 A2958\n";

    #[tokio::test]
    async fn golden_request_line_and_headers() {
        let server = TestServer::start(vec![vec![vec![Action::Write(ok(BODY))]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert_eq!(&fetch(&mut s).await.unwrap()[..], BODY);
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

    #[tokio::test]
    async fn chunked_body() {
        let resp = response("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n", b"6\r\nMETAR \r\n4\r\nKDOV\r\n0\r\n\r\n");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert_eq!(&fetch(&mut s).await.unwrap()[..], b"METAR KDOV");
    }

    #[tokio::test]
    async fn no_content_is_an_empty_ok() {
        let server = TestServer::start(vec![vec![vec![Action::Write(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec())]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert!(fetch(&mut s).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_is_never_followed() {
        let resp = b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://evil.example/\r\nContent-Length: 0\r\n\r\n".to_vec();
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]], vec![vec![Action::Write(ok(BODY))]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s).await, Err(Error::Http { status: 301 })));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(server.accept_count(), 1, "no second connection for the Location");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn server_error_is_an_http_error() {
        let resp = response("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\n", b"busy");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s).await, Err(Error::Http { status: 503 })));
    }

    #[tokio::test]
    async fn a_body_over_the_cap_is_rejected() {
        let big = vec![b'M'; 2 * 1024 * 1024 + 1];
        let server = TestServer::start(vec![vec![vec![Action::Write(ok(&big))]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s).await, Err(Error::BodyTooLarge { .. })));
    }

    #[tokio::test]
    async fn slow_headers_time_out() {
        let server = TestServer::start(vec![vec![vec![Action::StallThenClose(Duration::from_secs(5))]]]).await;
        let mut cfg = ClientConfig::obs();
        cfg.timeouts.response_headers = Duration::from_millis(200);
        let mut s = session(&server, cfg);
        assert!(matches!(fetch(&mut s).await, Err(Error::Timeout { phase: Phase::Headers })));
    }

    #[tokio::test]
    async fn a_reused_connection_that_closes_is_retried_once() {
        let server = TestServer::start(vec![
            vec![vec![Action::Write(ok(BODY)), Action::Close]],
            vec![vec![Action::Write(ok(b"second"))]],
        ])
        .await;
        let mut s = session(&server, ClientConfig::obs());
        assert_eq!(&fetch(&mut s).await.unwrap()[..], BODY);
        assert_eq!(&fetch(&mut s).await.unwrap()[..], b"second");
        assert_eq!(server.accept_count(), 2);
    }

    #[tokio::test]
    async fn a_gzip_response_is_a_protocol_error_never_decompressed() {
        let resp = response("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n", b"\x1f\x8b");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]).await;
        let mut s = session(&server, ClientConfig::obs());
        assert!(matches!(fetch(&mut s).await, Err(Error::Protocol(_))));
    }

    #[test]
    fn obs_config_bounds_the_body_at_two_megabytes() {
        let cfg = ClientConfig::obs();
        assert_eq!(cfg.limits.max_body_bytes, 2 * 1024 * 1024);
        assert_eq!(cfg.timeouts.body, Duration::from_secs(15));
        assert_eq!(cfg.timeouts.connect, Duration::from_secs(5));
    }
}
