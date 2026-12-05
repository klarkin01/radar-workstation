//! Where chunks come from (M-6 of the runtime-removal plan in `design/`). The live
//! poller and launch backfill are generic over [`ChunkStore`], so their
//! drivers run offline against `fake_store::FakeBucket` in tests and against
//! `http_ingest::S3Client` in production — the same seam as
//! `obs::task::MetarSource`.

use bytes::Bytes;

/// The two S3 requests the ingest drivers make. Arguments and results are
/// `http_ingest::S3Client`'s own. Blocking: a request runs on the caller's
/// thread, and the client's abort handle is what ends one early.
pub trait ChunkStore: Send {
    fn list_prefix(
        &mut self,
        prefix: &str,
        start_after: Option<&str>,
        continuation_token: Option<&str>,
        delimiter: Option<&str>,
    ) -> Result<Bytes, http_ingest::Error>;

    fn get_object(&mut self, key: &str) -> Result<Bytes, http_ingest::Error>;
}

impl ChunkStore for http_ingest::S3Client {
    fn list_prefix(
        &mut self,
        prefix: &str,
        start_after: Option<&str>,
        continuation_token: Option<&str>,
        delimiter: Option<&str>,
    ) -> Result<Bytes, http_ingest::Error> {
        http_ingest::S3Client::list_prefix(self, prefix, start_after, continuation_token, delimiter)
    }

    fn get_object(&mut self, key: &str) -> Result<Bytes, http_ingest::Error> {
        http_ingest::S3Client::get_object(self, key)
    }
}
