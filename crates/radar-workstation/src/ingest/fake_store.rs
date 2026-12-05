//! An in-memory chunk bucket for the offline driver tests
//! (`design/tokio-removal-plan.md` M-6/M-7). It answers `list_prefix` with
//! the XML `s3_poll::parse_list_xml` reads, honouring `prefix`,
//! `start_after`, `delimiter = "/"` and a page size, and `get_object` with
//! the stored bytes. Failures can be injected, every request is recorded,
//! and it can be told to hang: a hanging request blocks until the bucket's
//! abort handle is aborted, the way a real socket read ends. `Clone` shares
//! the state, so a test keeps a handle after the driver takes one.
//!
//! [`Driver`] is the thread plumbing those tests share (spawn, feed, stop,
//! wait), so the tests' assertions never see how a driver is run.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_ingest::AbortHandle;

use super::store::ChunkStore;
use super::{ChunkEnvelope, ChunkSink};
use crate::rt::{self, Shutdown, ShutdownTrigger};

/// A chunk key in the bucket's real layout
/// (`SITE/<seq>/<YYYYMMDD-HHMMSS>-<nnn>-<kind>`), so the drivers' key
/// parsing runs for real.
pub(crate) fn chunk_key(site: &str, seq: u64, n: usize, kind: char) -> String {
    format!("{site}/{seq}/20261203-120000-{n:03}-{kind}")
}

/// One request, as the bucket received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    List { prefix: String, start_after: Option<String>, delimiter: Option<String> },
    Get(String),
}

#[derive(Clone, Default)]
pub(crate) struct FakeBucket {
    inner: Arc<Mutex<Inner>>,
    /// What ends a hanging request: this copy's, not shared by clones, as a
    /// client's abort handle is its own.
    abort: AbortHandle,
}

struct Inner {
    objects: BTreeMap<String, Bytes>,
    page_size: usize,
    /// The next `fail_count` requests fail with `fail_with()`.
    fail_count: u32,
    fail_with: fn() -> http_ingest::Error,
    /// A `get_object` of one of these keys fails, once per entry.
    fail_gets: Vec<String>,
    hang: bool,
    /// A `get_object` of one of these keys hangs, as `hang` does.
    hang_gets: Vec<String>,
    requests: Vec<Request>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            objects: BTreeMap::new(),
            page_size: 1000,
            fail_count: 0,
            fail_with: || http_ingest::Error::Closed,
            fail_gets: Vec::new(),
            hang: false,
            hang_gets: Vec::new(),
            requests: Vec::new(),
        }
    }
}

/// A listing entry: an object key, or a `CommonPrefixes` folder.
enum Entry {
    Key(String),
    Folder(String),
}

impl Entry {
    fn name(&self) -> &str {
        match self {
            Self::Key(k) | Self::Folder(k) => k,
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

impl FakeBucket {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// This copy's requests end when `abort` is aborted, as
    /// `S3Client::with_abort` arranges for a real client.
    pub(crate) fn with_abort(mut self, abort: AbortHandle) -> Self {
        self.abort = abort;
        self
    }

    pub(crate) fn put(&self, key: &str, bytes: impl Into<Bytes>) {
        self.inner().objects.insert(key.to_string(), bytes.into());
    }

    /// One volume directory, one chunk per character of `kinds` (`'S'`,
    /// `'I'`, `'E'`, or anything else for an unknown suffix), numbered from
    /// one. Each chunk's body is its own key, so a test can tell what it was
    /// handed. Returns the keys in order.
    pub(crate) fn put_volume(&self, site: &str, seq: u64, kinds: &str) -> Vec<String> {
        let keys: Vec<String> = kinds.chars().enumerate().map(|(i, kind)| chunk_key(site, seq, i + 1, kind)).collect();
        for key in &keys {
            self.put(key, key.clone().into_bytes());
        }
        keys
    }

    pub(crate) fn remove(&self, key: &str) {
        self.inner().objects.remove(key);
    }

    /// Entries (keys plus folders) per listing page.
    pub(crate) fn set_page_size(&self, n: usize) {
        self.inner().page_size = n.max(1);
    }

    /// The next `n` requests, of either kind, fail with `error()`.
    pub(crate) fn fail_next(&self, n: u32, error: fn() -> http_ingest::Error) {
        let mut inner = self.inner();
        inner.fail_count = n;
        inner.fail_with = error;
    }

    /// The next `get_object(key)` fails with `Error::Closed`.
    pub(crate) fn fail_get(&self, key: &str) {
        self.inner().fail_gets.push(key.to_string());
    }

    /// While set, every request is recorded and then never answers: it
    /// blocks until the abort handle is aborted, then fails `Aborted`.
    pub(crate) fn hang(&self, on: bool) {
        self.inner().hang = on;
    }

    /// Every `get_object(key)` hangs, as [`Self::hang`] does; other
    /// requests are answered.
    pub(crate) fn hang_get(&self, key: &str) {
        self.inner().hang_gets.push(key.to_string());
    }

    pub(crate) fn requests(&self) -> Vec<Request> {
        self.inner().requests.clone()
    }

    pub(crate) fn gets(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .filter_map(|r| match r {
                Request::Get(key) => Some(key),
                Request::List { .. } => None,
            })
            .collect()
    }

    /// Records `request` and decides its fate: `None` hangs, `Some(Err)`
    /// is an injected failure, `Some(Ok(()))` goes on to be answered.
    fn admit(inner: &mut Inner, request: Request) -> Option<Result<(), http_ingest::Error>> {
        let (failing_get, hanging_get) = match &request {
            Request::Get(key) => (inner.fail_gets.iter().position(|k| k == key), inner.hang_gets.contains(key)),
            Request::List { .. } => (None, false),
        };
        inner.requests.push(request);
        if inner.hang || hanging_get {
            return None;
        }
        if inner.fail_count > 0 {
            inner.fail_count -= 1;
            return Some(Err((inner.fail_with)()));
        }
        if let Some(i) = failing_get {
            inner.fail_gets.remove(i);
            return Some(Err(http_ingest::Error::Closed));
        }
        Some(Ok(()))
    }

    fn list(inner: &Inner, prefix: &str, start_after: Option<&str>, token: Option<&str>, delimiter: Option<&str>) -> Bytes {
        let mut entries: Vec<Entry> = Vec::new();
        for key in inner.objects.keys().filter(|k| k.starts_with(prefix)) {
            let rest = &key[prefix.len()..];
            match (delimiter, delimiter.and_then(|d| rest.find(d))) {
                (Some(d), Some(i)) => {
                    let folder = format!("{prefix}{}", &rest[..i + d.len()]);
                    if !matches!(entries.last(), Some(Entry::Folder(f)) if *f == folder) {
                        entries.push(Entry::Folder(folder));
                    }
                }
                _ => entries.push(Entry::Key(key.clone())),
            }
        }
        // Keys are visited in order, so folders and keys are already sorted
        // by name; `start_after` and the continuation token both mean
        // "entries named after this".
        let after = token.or(start_after);
        let mut remaining = entries.into_iter().filter(|e| after.is_none_or(|a| e.name() > a));
        let page: Vec<Entry> = remaining.by_ref().take(inner.page_size).collect();
        let truncated = remaining.next().is_some();

        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        );
        xml.push_str(&format!("<Prefix>{}</Prefix>", escape(prefix)));
        xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
        if let (true, Some(last)) = (truncated, page.last()) {
            xml.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", escape(last.name())));
        }
        for entry in &page {
            match entry {
                Entry::Key(k) => xml.push_str(&format!("<Contents><Key>{}</Key><Size>1</Size></Contents>", escape(k))),
                Entry::Folder(f) => xml.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", escape(f))),
            }
        }
        xml.push_str("</ListBucketResult>");
        Bytes::from(xml)
    }
}

/// How often a hanging request looks at its abort handle.
const HANG_POLL: Duration = Duration::from_millis(2);

impl FakeBucket {
    /// An answer now, or — for a hanging bucket — `Aborted` once the abort
    /// handle is aborted. Called without the lock held.
    fn answer(&self, outcome: Option<Result<Bytes, http_ingest::Error>>) -> Result<Bytes, http_ingest::Error> {
        outcome.unwrap_or_else(|| {
            while !self.abort.is_aborted() {
                std::thread::sleep(HANG_POLL);
            }
            Err(http_ingest::Error::Aborted)
        })
    }
}

impl ChunkStore for FakeBucket {
    fn list_prefix(
        &mut self,
        prefix: &str,
        start_after: Option<&str>,
        continuation_token: Option<&str>,
        delimiter: Option<&str>,
    ) -> Result<Bytes, http_ingest::Error> {
        let outcome = {
            let mut inner = self.inner();
            let request = Request::List {
                prefix: prefix.to_string(),
                start_after: start_after.map(str::to_string),
                delimiter: delimiter.map(str::to_string),
            };
            Self::admit(&mut inner, request)
                .map(|admitted| admitted.map(|()| Self::list(&inner, prefix, start_after, continuation_token, delimiter)))
        };
        self.answer(outcome)
    }

    fn get_object(&mut self, key: &str) -> Result<Bytes, http_ingest::Error> {
        let outcome = {
            let mut inner = self.inner();
            Self::admit(&mut inner, Request::Get(key.to_string())).map(|admitted| {
                admitted.and_then(|()| inner.objects.get(key).cloned().ok_or(http_ingest::Error::Http { status: 404 }))
            })
        };
        self.answer(outcome)
    }
}

/// The test as the live poller's consumer: each chunk goes into the
/// [`Driver`]'s channel, and a consumer that has gone stops the poller.
impl ChunkSink for SyncSender<ChunkEnvelope> {
    fn chunk(&mut self, envelope: ChunkEnvelope) -> ControlFlow<()> {
        match self.send(envelope) {
            Ok(()) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(()),
        }
    }

    fn idle(&mut self, _now: Instant) {}
}

/// A collecting sink, for tests that call `S3Poller::poll_once` directly:
/// every chunk is kept, in delivery order, and it never breaks.
impl ChunkSink for Vec<ChunkEnvelope> {
    fn chunk(&mut self, envelope: ChunkEnvelope) -> ControlFlow<()> {
        self.push(envelope);
        ControlFlow::Continue(())
    }

    fn idle(&mut self, _now: Instant) {}
}

/// How long a [`Driver`] waits for anything before failing the test.
const WAIT: Duration = Duration::from_secs(5);

/// One ingest driver (`S3Poller::run`, `backfill::fetch`) running on its
/// own thread as `Pipeline` runs it, with the test as the consumer of its
/// chunks.
pub(crate) struct Driver<T> {
    trigger: ShutdownTrigger,
    abort: AbortHandle,
    chunks: Option<Receiver<ChunkEnvelope>>,
    thread: JoinHandle<T>,
    started: Instant,
}

impl<T: Send + 'static> Driver<T> {
    /// Starts `driver(chunk sender, shutdown, abort handle)` on a thread;
    /// its chunks queue in a channel of `capacity`. The driver gives the
    /// abort handle to its store, as `Pipeline` gives one to its client.
    pub(crate) fn start(
        capacity: usize,
        driver: impl FnOnce(SyncSender<ChunkEnvelope>, Shutdown, AbortHandle) -> T + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel(capacity);
        let (trigger, shutdown) = rt::shutdown();
        let abort = AbortHandle::new();
        let driver_abort = abort.clone();
        let thread = rt::spawn("rw-test-driver", move || driver(tx, shutdown, driver_abort)).expect("driver thread");
        Self { trigger, abort, chunks: Some(rx), thread, started: Instant::now() }
    }

    /// Time since [`Self::start`].
    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn recv(&mut self, within: Duration) -> Option<ChunkEnvelope> {
        let rx = self.chunks.as_ref().expect("the consumer was dropped");
        rx.recv_timeout(within).ok()
    }

    /// The next chunk's body — its key, for a [`FakeBucket::put_volume`]
    /// chunk.
    pub(crate) fn next(&mut self) -> String {
        let envelope = self.recv(WAIT).expect("a chunk within the wait");
        String::from_utf8(envelope.raw_bytes.to_vec()).expect("a key")
    }

    /// The next `n` chunks' bodies.
    pub(crate) fn take(&mut self, n: usize) -> Vec<String> {
        (0..n).map(|_| self.next()).collect()
    }

    /// Whether no chunk arrives within `d`.
    pub(crate) fn nothing_within(&mut self, d: Duration) -> bool {
        self.recv(d).is_none()
    }

    /// Drops the consumer, as a chain that has gone away would.
    pub(crate) fn drop_consumer(&mut self) {
        self.chunks = None;
    }

    /// Waits until `pred` holds; panics naming `what` after the wait.
    pub(crate) fn wait_until(&self, what: &str, pred: impl FnMut() -> bool) {
        crate::test_support::wait_until(WAIT, what, pred);
    }

    /// Waits for the driver to return on its own: its result, and how long
    /// after [`Self::start`] it returned.
    pub(crate) fn join(self) -> (T, Duration) {
        // The trigger and the consumer stay alive until the driver returns:
        // dropping either would itself end the driver.
        let Self { thread, started, trigger: _trigger, abort: _abort, chunks: _chunks } = self;
        let result = crate::test_support::join_within(thread, WAIT, "the driver to return");
        (result, started.elapsed())
    }

    /// Stops the driver the way `Pipeline::shutdown` does — trigger, then
    /// abort — and joins: the result, and how long the driver took to
    /// return after the trigger.
    pub(crate) fn stop(self) -> (T, Duration) {
        let at = Instant::now();
        self.trigger.trigger();
        self.abort.abort();
        let (result, _) = self.join();
        (result, at.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(bucket: &mut FakeBucket, prefix: &str, after: Option<&str>, token: Option<&str>, delim: Option<&str>) -> String {
        String::from_utf8(bucket.list_prefix(prefix, after, token, delim).unwrap().to_vec()).unwrap()
    }

    #[test]
    fn folders_are_listed_once_each_with_a_delimiter() {
        let mut bucket = FakeBucket::default();
        bucket.put("KDOX/9/a-S", "s");
        bucket.put("KDOX/9/b-I", "i");
        bucket.put("KDOX/10/a-S", "s");
        bucket.put("KLWX/1/a-S", "s");
        let xml = listing(&mut bucket, "KDOX/", None, None, Some("/"));
        assert!(xml.contains("<Prefix>KDOX/10/</Prefix></CommonPrefixes>"), "{xml}");
        assert_eq!(xml.matches("<Prefix>KDOX/9/</Prefix>").count(), 1, "{xml}");
        assert!(!xml.contains("KLWX") && !xml.contains("<Key>"), "{xml}");
    }

    #[test]
    fn start_after_and_pages_cover_every_key_once() {
        let mut bucket = FakeBucket::default();
        for n in 1..=5 {
            bucket.put(&format!("KDOX/9/k{n}"), "x");
        }
        bucket.set_page_size(2);
        let first = listing(&mut bucket, "KDOX/9/", Some("KDOX/9/k1"), None, None);
        assert!(first.contains("<IsTruncated>true</IsTruncated>") && first.contains("<Key>KDOX/9/k3</Key>"), "{first}");
        assert!(!first.contains("k1<"), "{first}");
        let next = listing(&mut bucket, "KDOX/9/", None, Some("KDOX/9/k3"), None);
        assert!(next.contains("<IsTruncated>false</IsTruncated>") && next.contains("k4") && next.contains("k5"), "{next}");
    }

    #[test]
    fn injected_failures_are_consumed_and_requests_recorded() {
        let mut bucket = FakeBucket::default();
        bucket.put("K/1/a", "a");
        bucket.fail_next(1, || http_ingest::Error::Http { status: 503 });
        assert!(matches!(bucket.get_object("K/1/a"), Err(http_ingest::Error::Http { status: 503 })));
        bucket.fail_get("K/1/a");
        assert!(matches!(bucket.get_object("K/1/a"), Err(http_ingest::Error::Closed)));
        assert_eq!(&bucket.get_object("K/1/a").unwrap()[..], b"a");
        assert!(matches!(bucket.get_object("K/1/b"), Err(http_ingest::Error::Http { status: 404 })));
        bucket.remove("K/1/a");
        assert!(matches!(bucket.get_object("K/1/a"), Err(http_ingest::Error::Http { status: 404 })));
        assert_eq!(bucket.gets().len(), 5);
    }
}
