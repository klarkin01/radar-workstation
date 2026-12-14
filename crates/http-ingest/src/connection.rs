use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use rustls::{ClientConnection, StreamOwned};

use crate::abort::AbortHandle;
use crate::config::{ClientConfig, Limits, Timeouts};
use crate::error::{Error, Phase};
use crate::resolve::Resolver;
use crate::response::{parse_chunk_size_line, parse_head, BodyFraming, Head};
use crate::tls;

/// Bodies of non-2xx responses are read and discarded (to keep the
/// connection reusable) only up to this size; a larger error body isn't
/// worth the read, so the connection is dropped instead.
const DISCARD_CAP: u64 = 8 * 1024;
const READ_CHUNK: usize = 8 * 1024;

/// The production stream: rustls over a blocking socket.
pub(crate) type TlsStream = StreamOwned<ClientConnection, TcpStream>;

/// A blocking stream whose reads and writes can be bounded. Implemented for
/// the TLS stream production uses and for the plaintext `TcpStream`
/// `#[cfg(test)]` code uses against a loopback server.
pub(crate) trait Transport: Read + Write {
    /// Bounds every later read and write to `remaining`. Never zero.
    fn set_deadline(&self, remaining: Duration) -> io::Result<()>;
}

impl Transport for TcpStream {
    fn set_deadline(&self, remaining: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(remaining))?;
        self.set_write_timeout(Some(remaining))
    }
}

impl Transport for TlsStream {
    fn set_deadline(&self, remaining: Duration) -> io::Result<()> {
        self.sock.set_deadline(remaining)
    }
}

/// Sets `stream`'s timeouts to what is left until `deadline`. A deadline
/// already past is a `TimedOut` error here, since a socket rejects a zero
/// timeout.
fn arm_deadline<T: Transport + ?Sized>(stream: &T, deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ErrorKind::TimedOut.into());
    }
    stream.set_deadline(remaining)
}

/// Whether `e` is an expired socket timeout. On Linux that is `WouldBlock`
/// (EAGAIN), not `TimedOut`, so both count.
fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Read buffer plus the underlying stream. Generic so production can
/// instantiate `Wire<TlsStream>` while `#[cfg(test)]` code instantiates
/// `Wire<TcpStream>` against a plaintext loopback server — the one seam that
/// lets D-d avoid a feature flag.
pub(crate) struct Wire<S> {
    stream: S,
    rbuf: BytesMut,
}

impl<S: Transport> Wire<S> {
    fn new(stream: S) -> Self {
        Self { stream, rbuf: BytesMut::new() }
    }

    /// Reads more bytes from the socket into `rbuf`, before `deadline`. EOF
    /// is an error here, since every caller still needs bytes.
    fn read_more(&mut self, deadline: Instant, phase: Phase, any_bytes: &mut bool) -> Result<(), Internal> {
        let mut tmp = [0u8; READ_CHUNK];
        let n = loop {
            match arm_deadline(&self.stream, deadline).and_then(|()| self.stream.read(&mut tmp)) {
                Ok(n) => break n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if is_timeout(&e) => return Err(Internal::Timeout(phase)),
                Err(_) => return Err(Internal::Io(*any_bytes)),
            }
        };
        if n == 0 {
            return Err(Internal::Io(*any_bytes));
        }
        *any_bytes = true;
        self.rbuf.extend_from_slice(&tmp[..n]);
        Ok(())
    }

    /// Writes all of `buf` and flushes it, before `deadline`.
    fn write_all(&mut self, mut buf: &[u8], deadline: Instant) -> io::Result<()> {
        while !buf.is_empty() {
            arm_deadline(&self.stream, deadline)?;
            match self.stream.write(buf) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => buf = &buf[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        arm_deadline(&self.stream, deadline)?;
        self.stream.flush()
    }
}

pub(crate) struct Connection<S> {
    wire: Wire<S>,
    /// Whether this connection may be reused for another request. Set to
    /// `false` on any error other than a discarded small non-2xx body.
    pub(crate) reusable: bool,
}

/// Outcome of one request attempt, as `S3Client` needs it to implement the
/// D-a/1.1 retry rule without `Connection` knowing anything about retries.
pub(crate) enum Attempt {
    Success(Bytes),
    /// The peer closed the connection before any response byte arrived.
    /// Always safe to retry on a fresh connection — the request was never
    /// processed.
    ClosedEmpty,
    Failed(Error),
}

/// Internal outcome of a read step, before it's known whether any bytes were
/// observed for *this* response (which determines `ClosedEmpty` eligibility).
enum Internal {
    Timeout(Phase),
    /// `bool` is whether any response bytes had already been observed when
    /// this I/O error occurred.
    Io(bool),
    /// An error with its own well-defined `Error` variant (protocol
    /// violation, body-too-large, ...).
    Fatal(Error),
}

/// A TCP connection to the first of `addrs` that accepts one, all before
/// `deadline`, armed in `abort` and with Nagle off.
fn open_tcp(addrs: &[SocketAddr], deadline: Instant, abort: &AbortHandle) -> Result<TcpStream, Error> {
    let mut last_error = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(addr, remaining) {
            Ok(tcp) => {
                abort.arm(&tcp)?;
                tcp.set_nodelay(true).map_err(Error::Connect)?;
                return Ok(tcp);
            }
            Err(e) => last_error = Some(e),
        }
    }
    match last_error {
        Some(e) if !is_timeout(&e) && Instant::now() < deadline => Err(Error::Connect(e)),
        None if addrs.is_empty() => Err(Error::Connect(io::Error::new(ErrorKind::NotFound, "no address to connect to"))),
        _ => Err(Error::Timeout { phase: Phase::Connect }),
    }
}

impl Connection<TlsStream> {
    /// DNS and TCP connect share one deadline (`Timeouts::connect`), and the
    /// TLS handshake has its own (ADR-0036 §7).
    pub(crate) fn connect(
        host: &'static str,
        resolver: &Resolver,
        tls_config: &Arc<rustls::ClientConfig>,
        cfg: &ClientConfig,
        abort: &AbortHandle,
    ) -> Result<Self, Error> {
        if abort.is_aborted() {
            return Err(Error::Aborted);
        }
        let connect_deadline = Instant::now() + cfg.timeouts.connect;
        let addrs = resolver.resolve(host, connect_deadline)?;
        let mut tcp = open_tcp(&addrs, connect_deadline, abort)?;

        let server_name = tls::server_name(host)?;
        let mut conn = ClientConnection::new(Arc::clone(tls_config), server_name)
            .map_err(|e| Error::Tls(io::Error::new(ErrorKind::InvalidData, e)))?;
        let tls_deadline = Instant::now() + cfg.timeouts.tls_handshake;
        while conn.is_handshaking() {
            match arm_deadline(&tcp, tls_deadline).and_then(|()| conn.complete_io(&mut tcp)) {
                // No progress while still handshaking: the peer closed.
                Ok((0, 0)) => return Err(Error::Tls(ErrorKind::UnexpectedEof.into())),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if is_timeout(&e) => return Err(Error::Timeout { phase: Phase::Tls }),
                Err(e) => return Err(Error::Tls(e)),
            }
        }

        Ok(Self { wire: Wire::new(StreamOwned::new(conn, tcp)), reusable: true })
    }
}

impl<S: Transport> Connection<S> {
    /// One request and its response. Each phase has one deadline, set when
    /// the phase starts, that bounds the whole phase rather than each read
    /// in it, so a peer dripping bytes cannot stretch it. The headers phase
    /// starts before the request is written and covers the write (ADR-0036 §8):
    /// a write that cannot finish is `Timeout { phase: Headers }`, and is not
    /// retried, since part of the request may have been sent.
    pub(crate) fn round_trip(&mut self, request: &[u8], limits: &Limits, timeouts: &Timeouts) -> Attempt {
        let mut any_bytes = false;

        let headers_deadline = Instant::now() + timeouts.response_headers;
        match self.wire.write_all(request, headers_deadline) {
            Ok(()) => {}
            Err(e) if is_timeout(&e) => return self.finish_with_internal(Internal::Timeout(Phase::Headers)),
            Err(_) => {
                self.reusable = false;
                return Attempt::ClosedEmpty;
            }
        }

        let head = match self.read_head(limits, headers_deadline, &mut any_bytes) {
            Ok(head) => head,
            Err(internal) => return self.finish_with_internal(internal),
        };
        self.wire.rbuf.advance(head.head_len);

        let is_2xx = (200..300).contains(&head.status);
        let cap = if is_2xx { limits.max_body_bytes } else { DISCARD_CAP.min(limits.max_body_bytes) };

        let body_deadline = Instant::now() + timeouts.body;
        match self.read_body(head.framing, cap, body_deadline, &mut any_bytes) {
            Ok(bytes) => {
                self.reusable = !head.connection_close;
                if is_2xx {
                    Attempt::Success(bytes)
                } else {
                    Attempt::Failed(Error::Http { status: head.status })
                }
            }
            // A non-2xx body bigger than the discard cap: not worth reading
            // further. Drop the connection but surface the real HTTP
            // status, not BodyTooLarge — the cap here is a reuse heuristic,
            // not the actual protocol limit.
            Err(Internal::Fatal(Error::BodyTooLarge { .. })) if !is_2xx => {
                self.reusable = false;
                Attempt::Failed(Error::Http { status: head.status })
            }
            Err(internal) => self.finish_with_internal(internal),
        }
    }

    fn finish_with_internal(&mut self, internal: Internal) -> Attempt {
        self.reusable = false;
        match internal {
            Internal::Timeout(phase) => Attempt::Failed(Error::Timeout { phase }),
            Internal::Io(false) => Attempt::ClosedEmpty,
            Internal::Io(true) => Attempt::Failed(Error::Closed),
            Internal::Fatal(e) => Attempt::Failed(e),
        }
    }

    fn read_head(&mut self, limits: &Limits, deadline: Instant, any_bytes: &mut bool) -> Result<Head, Internal> {
        loop {
            if let Some(head) = parse_head(&self.wire.rbuf, limits).map_err(Internal::Fatal)? {
                return Ok(head);
            }
            self.wire.read_more(deadline, Phase::Headers, any_bytes)?;
        }
    }

    fn read_body(
        &mut self,
        framing: BodyFraming,
        max_body_bytes: u64,
        deadline: Instant,
        any_bytes: &mut bool,
    ) -> Result<Bytes, Internal> {
        match framing {
            BodyFraming::None => Ok(Bytes::new()),
            BodyFraming::ContentLength(len) => {
                if len > max_body_bytes {
                    return Err(Internal::Fatal(Error::BodyTooLarge { len, limit: max_body_bytes }));
                }
                self.read_exact_body(len as usize, deadline, any_bytes)
            }
            BodyFraming::Chunked => self.read_chunked_body(max_body_bytes, deadline, any_bytes),
        }
    }

    fn fill_to(&mut self, needed: usize, deadline: Instant, any_bytes: &mut bool) -> Result<(), Internal> {
        while self.wire.rbuf.len() < needed {
            self.wire.read_more(deadline, Phase::Body, any_bytes)?;
        }
        Ok(())
    }

    fn read_exact_body(&mut self, len: usize, deadline: Instant, any_bytes: &mut bool) -> Result<Bytes, Internal> {
        self.fill_to(len, deadline, any_bytes)?;
        // Exactly `len` bytes; trailing bytes belong to the next response on
        // a keepalive connection and must stay in the read buffer.
        Ok(self.wire.rbuf.split_to(len).freeze())
    }

    fn read_chunked_body(
        &mut self,
        max_body_bytes: u64,
        deadline: Instant,
        any_bytes: &mut bool,
    ) -> Result<Bytes, Internal> {
        let mut out = BytesMut::new();
        loop {
            let (size, consumed) = loop {
                match parse_chunk_size_line(&self.wire.rbuf) {
                    Ok(Some(v)) => break v,
                    Ok(None) => self.wire.read_more(deadline, Phase::Body, any_bytes)?,
                    Err(e) => return Err(Internal::Fatal(e)),
                }
            };
            self.wire.rbuf.advance(consumed);

            if size == 0 {
                // No chunk trailers supported (see response.rs) — the
                // terminator is exactly one more CRLF.
                self.fill_to(2, deadline, any_bytes)?;
                if &self.wire.rbuf[..2] != b"\r\n" {
                    return Err(Internal::Fatal(Error::Protocol("chunk trailers not supported")));
                }
                self.wire.rbuf.advance(2);
                return Ok(out.freeze());
            }

            let new_total = out.len() as u64 + size;
            if new_total > max_body_bytes {
                return Err(Internal::Fatal(Error::BodyTooLarge { len: new_total, limit: max_body_bytes }));
            }

            self.fill_to(size as usize + 2, deadline, any_bytes)?;
            let chunk = self.wire.rbuf.split_to(size as usize);
            if &self.wire.rbuf[..2] != b"\r\n" {
                return Err(Internal::Fatal(Error::Protocol("malformed chunk terminator")));
            }
            self.wire.rbuf.advance(2);
            out.extend_from_slice(&chunk);
        }
    }
}

#[cfg(test)]
impl Connection<TcpStream> {
    /// Plaintext connect for `#[cfg(test)]` loopback tests only (D-d). This
    /// path is compiled out of release builds — `S3Client` only ever
    /// constructs the TLS variant above. Armed in `abort` like the TLS path,
    /// so the abort tests run in plaintext.
    pub(crate) fn connect_plaintext(addr: SocketAddr, cfg: &ClientConfig, abort: &AbortHandle) -> Result<Self, Error> {
        let tcp = open_tcp(&[addr], Instant::now() + cfg.timeouts.connect, abort)?;
        Ok(Self { wire: Wire::new(tcp), reusable: true })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_server::{Action, TestServer};

    fn cfg() -> ClientConfig {
        ClientConfig::default()
    }

    fn short_timeouts() -> ClientConfig {
        ClientConfig {
            timeouts: Timeouts {
                connect: Duration::from_millis(200),
                tls_handshake: Duration::from_millis(200),
                response_headers: Duration::from_millis(200),
                body: Duration::from_millis(200),
            },
            limits: Limits::default(),
        }
    }

    fn ok_response(body: &[u8]) -> Vec<u8> {
        let mut resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        resp.extend_from_slice(body);
        resp
    }

    #[test]
    fn single_round_trip_returns_body_and_records_request() {
        let server = TestServer::start(vec![vec![vec![Action::Write(ok_response(b"hello"))]]]);
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();

        let req = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Success(bytes) => assert_eq!(&bytes[..], b"hello"),
            _ => panic!("expected success"),
        }
        assert_eq!(server.requests()[0], req);
    }

    #[test]
    fn keepalive_reuses_one_connection_for_two_requests() {
        let server = TestServer::start(vec![vec![
            vec![Action::Write(ok_response(b"one"))],
            vec![Action::Write(ok_response(b"two"))],
        ]])
        ;
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();

        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        assert!(matches!(conn.round_trip(req, &cfg.limits, &cfg.timeouts), Attempt::Success(_)));
        assert!(conn.reusable);
        assert!(matches!(conn.round_trip(req, &cfg.limits, &cfg.timeouts), Attempt::Success(_)));

        assert_eq!(server.accept_count(), 1);
    }

    #[test]
    fn server_close_after_response_surfaces_as_closed_empty_on_next_attempt() {
        let server = TestServer::start(vec![
            vec![vec![Action::Write(ok_response(b"one")), Action::Close]],
            vec![vec![Action::Write(ok_response(b"two"))]],
        ])
        ;
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        assert!(matches!(conn.round_trip(req, &cfg.limits, &cfg.timeouts), Attempt::Success(_)));

        // Reusing the now-dead connection should surface ClosedEmpty, which
        // is what `S3Client` uses to trigger the retry-on-fresh-connection path.
        assert!(matches!(conn.round_trip(req, &cfg.limits, &cfg.timeouts), Attempt::ClosedEmpty));
        assert!(!conn.reusable);
    }

    #[test]
    fn closes_mid_body_is_closed_not_short_success() {
        let mut partial = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec();
        partial.extend_from_slice(b"short");
        let server = TestServer::start(vec![vec![vec![Action::Write(partial), Action::Close]]]);
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Failed(Error::Closed) => {}
            other => panic!("expected Failed(Closed), got a different outcome ({})", matches!(other, Attempt::Success(_))),
        }
    }

    #[test]
    fn head_then_stall_times_out_on_body() {
        let mut partial = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec();
        partial.extend_from_slice(b"short");
        let server = TestServer::start(vec![vec![vec![
            Action::Write(partial),
            Action::StallThenClose(Duration::from_secs(5)),
        ]]])
        ;
        let cfg = short_timeouts();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Failed(Error::Timeout { phase: Phase::Body }) => {}
            _ => panic!("expected Timeout on Body phase"),
        }
    }

    #[test]
    fn accepts_but_sends_nothing_times_out_on_headers() {
        let server = TestServer::start(vec![vec![vec![Action::StallThenClose(Duration::from_secs(5))]]]);
        let cfg = short_timeouts();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Failed(Error::Timeout { phase: Phase::Headers }) => {}
            _ => panic!("expected Timeout on Headers phase"),
        }
    }

    /// Headers and body phases of 300 ms, against a peer that sends one byte
    /// every 100 ms: every single read is quick, so only a whole-phase
    /// deadline catches it (ADR-0036 §8).
    fn drip_timeouts() -> ClientConfig {
        let mut cfg = short_timeouts();
        cfg.timeouts.response_headers = Duration::from_millis(300);
        cfg.timeouts.body = Duration::from_millis(300);
        cfg
    }

    const DRIP_EVERY: Duration = Duration::from_millis(100);

    #[test]
    fn a_dripped_head_times_out_on_the_headers_phase_deadline() {
        let server =
            TestServer::start(vec![vec![vec![Action::Drip { bytes: ok_response(b"hello"), every: DRIP_EVERY }]]]);
        let cfg = drip_timeouts();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        let start = std::time::Instant::now();
        let outcome = conn.round_trip(req, &cfg.limits, &cfg.timeouts);
        assert!(matches!(outcome, Attempt::Failed(Error::Timeout { phase: Phase::Headers })), "expected Timeout on Headers");
        assert!(start.elapsed() < Duration::from_millis(600), "{:?}", start.elapsed());
        assert!(!conn.reusable);
    }

    #[test]
    fn a_dripped_body_times_out_on_the_body_phase_deadline() {
        let body = vec![b'x'; 100];
        let server = TestServer::start(vec![vec![vec![
            Action::Write(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec()),
            Action::Drip { bytes: body, every: DRIP_EVERY },
        ]]])
        ;
        let cfg = drip_timeouts();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        let start = std::time::Instant::now();
        let outcome = conn.round_trip(req, &cfg.limits, &cfg.timeouts);
        assert!(matches!(outcome, Attempt::Failed(Error::Timeout { phase: Phase::Body })), "expected Timeout on Body");
        assert!(start.elapsed() < Duration::from_millis(600), "{:?}", start.elapsed());
    }

    #[test]
    fn two_responses_in_one_write_both_parse_correctly() {
        let mut combined = ok_response(b"first");
        combined.extend_from_slice(&ok_response(b"second"));
        let server = TestServer::start(vec![vec![
            vec![Action::Write(combined)],
            vec![], // second request gets no fresh write — its response was already sent
        ]])
        ;
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";

        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Success(bytes) => assert_eq!(&bytes[..], b"first"),
            _ => panic!("expected success"),
        }
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Success(bytes) => assert_eq!(&bytes[..], b"second"),
            _ => panic!("expected success"),
        }
    }

    #[test]
    fn connect_to_closed_port_fails_with_connect_error() {
        // Bind then drop immediately to obtain a port nothing is listening on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let cfg = short_timeouts();
        let result = Connection::connect_plaintext(addr, &cfg, &AbortHandle::new());
        assert!(matches!(result, Err(Error::Connect(_))));
    }

    #[test]
    fn body_larger_than_limit_is_body_too_large_and_drops_connection() {
        let body = vec![b'x'; 100];
        let server = TestServer::start(vec![vec![vec![Action::Write(ok_response(&body))]]]);
        let mut cfg = cfg();
        cfg.limits.max_body_bytes = 10;
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Failed(Error::BodyTooLarge { .. }) => {}
            _ => panic!("expected BodyTooLarge"),
        }
        assert!(!conn.reusable);
    }

    #[test]
    fn non_2xx_small_body_is_http_error_and_reusable() {
        let mut resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\n".to_vec();
        resp.extend_from_slice(b"no");
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]);
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Failed(Error::Http { status: 404 }) => {}
            _ => panic!("expected Http(404)"),
        }
        assert!(conn.reusable);
    }

    #[test]
    fn non_2xx_large_body_is_http_error_and_drops_connection() {
        let body = vec![b'x'; (DISCARD_CAP as usize) + 1];
        let mut resp = format!("HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        resp.extend_from_slice(&body);
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]);
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Failed(Error::Http { status: 500 }) => {}
            _ => panic!("expected Http(500)"),
        }
        assert!(!conn.reusable);
    }

    #[test]
    fn chunked_response_decodes_correctly() {
        let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let mut resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        resp.extend_from_slice(body);
        let server = TestServer::start(vec![vec![vec![Action::Write(resp)]]]);
        let cfg = cfg();
        let mut conn = Connection::connect_plaintext(server.addr, &cfg, &AbortHandle::new()).unwrap();
        let req = b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n";
        match conn.round_trip(req, &cfg.limits, &cfg.timeouts) {
            Attempt::Success(bytes) => assert_eq!(&bytes[..], b"hello world"),
            _ => panic!("expected success"),
        }
    }
}
