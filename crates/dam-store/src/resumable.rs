//! Resumable uploads: the engine behind TUS.
//!
//! ## The constraint
//!
//! A TUS client PATCHes chunks of whatever size it likes — 64 KB is a common default — and S3
//! refuses a multipart part below 5 MiB except the last. Chunks therefore cannot map onto
//! parts. They accumulate into a **tail**, and the tail becomes a part once it is large
//! enough.
//!
//! ## The tail lives in object storage
//!
//! Not in the process. That is the difference between a resumable upload and a sticky-session
//! one: a client reconnecting to a different node has to be able to continue, and a node that
//! dies must not take the upload with it. The cost is one small read and one small write per
//! sub-minimum chunk, which is the right trade for an upload measured in minutes.
//!
//! ## State is the caller's
//!
//! [`ResumableSession`] is a value the caller persists (a row) and hands back. Nothing here
//! keeps a map of live uploads, so any node can serve any PATCH and a restart loses nothing.
//! Each call mutates the session; the caller writes it back.
//!
//! ## What is deliberately not here
//!
//! No HTTP, no header parsing, no expiry policy. The TUS surface maps onto these four
//! functions, and keeping the rules out of the handler is what makes them testable against a
//! real server.

use crate::{BlobStore, Error, Key, MIN_PART_SIZE, Result};
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use dam_core::StorageClass;
use uuid::Uuid;

/// Multipart primitives driven across requests.
///
/// Separate from [`BlobStore`], which is deliberately narrow and documents multipart as
/// sitting *above* it. [`crate::MultipartUpload`] owns its part list and borrows the store,
/// which is right for a single-pass upload and wrong here: a TUS upload spans many HTTP
/// requests and many processes, so the part list lives in the session row and every call is
/// stateless.
#[async_trait]
pub trait ResumableStore: BlobStore {
    /// Opens a multipart upload, returning the backend's id.
    async fn begin_resumable(&self, key: &Key, class: StorageClass) -> Result<String>;

    /// Uploads one part, returning its ETag for the completion list.
    async fn upload_resumable_part(
        &self,
        key: &Key,
        upload_id: &str,
        part_number: i32,
        body: Bytes,
    ) -> Result<String>;

    /// Assembles the parts, in the order given.
    async fn finish_resumable(
        &self,
        key: &Key,
        upload_id: &str,
        parts: &[PartRecord],
    ) -> Result<()>;

    /// Discards the upload and every part. Idempotent.
    async fn abort_resumable(&self, key: &Key, upload_id: &str) -> Result<()>;
}

/// One recorded part of the underlying multipart upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartRecord {
    pub number: i32,
    pub etag: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Active,
    Completed,
    Terminated,
}

/// Everything needed to resume an upload, and nothing else.
///
/// Every field is what a database row would hold. There is no handle to an open connection or
/// an in-memory buffer, which is what makes a hand-off between nodes work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumableSession {
    /// Ours, not the client's — it becomes part of an object key.
    pub id: String,
    pub tenant: Uuid,
    /// `None` for TUS `Upload-Defer-Length`, where the client does not know the size yet.
    pub declared_length: Option<u64>,
    /// Bytes accepted so far. The authoritative answer to a TUS `HEAD`.
    pub offset: u64,
    /// The backend's multipart upload id, created lazily — a small upload never opens one.
    pub s3_upload_id: Option<String>,
    pub parts: Vec<PartRecord>,
    /// Bytes held in the tail object, below the part minimum.
    pub tail_len: u64,
    pub status: SessionStatus,
}

impl ResumableSession {
    pub fn new(id: String, tenant: Uuid, declared_length: Option<u64>) -> Self {
        Self {
            id,
            tenant,
            declared_length,
            offset: 0,
            s3_upload_id: None,
            parts: Vec::new(),
            tail_len: 0,
            status: SessionStatus::Active,
        }
    }

    /// Where the assembled object lands.
    pub fn staging_key(&self) -> Result<Key> {
        Key::staging(self.tenant, &self.id)
    }

    /// Where the sub-minimum remainder is parked between chunks.
    pub fn tail_key(&self) -> Result<Key> {
        Key::staging(self.tenant, &format!("{}-tail", self.id))
    }

    /// Remaining bytes, when the client declared a length.
    pub fn remaining(&self) -> Option<u64> {
        self.declared_length.map(|l| l.saturating_sub(self.offset))
    }

    fn require_active(&self) -> Result<()> {
        match self.status {
            SessionStatus::Active => Ok(()),
            SessionStatus::Completed => Err(Error::Backend(format!(
                "upload {} is already complete; appending would modify an object already \
                 handed to the caller under a content-addressed key",
                self.id
            ))),
            SessionStatus::Terminated => {
                Err(Error::Backend(format!("upload {} was terminated", self.id)))
            }
        }
    }
}

/// What a PATCH did.
///
/// An offset conflict is an outcome rather than an error: it is the normal way a client whose
/// connection dropped mid-chunk discovers where to resume, and TUS answers it with a `409`
/// carrying the authoritative offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchOutcome {
    Accepted { new_offset: u64 },
    OffsetConflict { expected: u64, got: u64 },
}

/// The most of one streamed PATCH held in memory at once.
///
/// [`patch_stream`] writes the body out as a part each time this much has arrived, rather than collecting
/// the whole chunk first. Bigger than [`MIN_PART_SIZE`] so a flushed part is always legal on its own, and
/// small enough that a few dozen concurrent uploads hold hundreds of megabytes between them rather than a
/// whole chunk each. It also sets the part size for a client that sends chunks larger than this, which caps
/// such an upload at S3's 10,000 parts of this size (about 156 GiB); a client sending smaller chunks gets
/// one part per chunk, exactly as before.
pub const STREAM_PART_BYTES: usize = 16 * 1024 * 1024;

const _: () = assert!(STREAM_PART_BYTES >= MIN_PART_SIZE);

/// Why a streamed PATCH failed.
///
/// Two variants because the caller answers them differently: a body that could not be read is the
/// client's (it went away, or sent more than the caller allows), and a store failure is ours.
#[derive(Debug)]
pub enum StreamError<E> {
    /// The body stream yielded an error. Nothing was recorded on the session.
    Body(E),
    /// The session refused the bytes or the store failed. Nothing was recorded on the session.
    Store(Error),
}

impl<E> From<Error> for StreamError<E> {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

/// Appends a chunk at `at_offset`.
///
/// [`patch_stream`] with a body that has already been read. For callers that hold the bytes anyway — a
/// transfer reading a file, a test — and nothing that serves a request: there, read the body as a stream.
pub async fn patch<S: ResumableStore + ?Sized>(
    store: &S,
    session: &mut ResumableSession,
    at_offset: u64,
    chunk: Bytes,
    class: StorageClass,
) -> Result<PatchOutcome> {
    let body = futures::stream::iter([Ok::<_, std::convert::Infallible>(chunk)]);
    patch_stream(store, session, at_offset, body, class)
        .await
        .map_err(|error| match error {
            StreamError::Store(error) => error,
            StreamError::Body(never) => match never {},
        })
}

/// Appends a body, read as a stream, at `at_offset`.
///
/// Everything that can refuse the PATCH without its bytes is checked before the stream is first polled —
/// the session's state and the offset — so a caller that has already authorised and loaded the session
/// reads nothing it is going to throw away. The body is then written out a part at a time
/// ([`STREAM_PART_BYTES`]), so a large chunk is never held whole.
///
/// All or nothing as far as `session` is concerned: it changes only when every byte has landed. If the
/// stream or the store fails part way, parts may already have been uploaded, but the session still names
/// the old offset and the old part list, and a retry from that offset uploads the same part numbers again
/// — which S3 treats as replacing them. A multipart upload this call opened is aborted, since the session
/// will never name it. The tail object is only rewritten or deleted at the end.
pub async fn patch_stream<S, B, E>(
    store: &S,
    session: &mut ResumableSession,
    at_offset: u64,
    body: B,
    class: StorageClass,
) -> std::result::Result<PatchOutcome, StreamError<E>>
where
    S: ResumableStore + ?Sized,
    B: futures::Stream<Item = std::result::Result<Bytes, E>>,
{
    session.require_active()?;

    if at_offset != session.offset {
        // Includes the replay case — a client retrying a chunk whose response was lost sends
        // it at the *previous* offset. Accepting that would silently duplicate the bytes and
        // produce an object whose digest matches nothing the client can compute.
        return Ok(PatchOutcome::OffsetConflict {
            expected: session.offset,
            got: at_offset,
        });
    }

    // Worked on a copy, so the caller's session changes only on success — see the doc comment.
    let mut next = session.clone();
    match append(store, session, &mut next, body, class).await {
        Ok(()) => {
            let new_offset = next.offset;
            *session = next;
            Ok(PatchOutcome::Accepted { new_offset })
        }
        Err(error) => {
            // Opened by this call and recorded nowhere: the retry opens its own, so this one would only
            // hold its parts, billed, until something aborted it. Best effort — the error that matters is
            // the one being returned.
            if session.s3_upload_id.is_none()
                && let Some(opened) = &next.s3_upload_id
                && let Ok(key) = next.staging_key()
                && let Err(abort) = store.abort_resumable(&key, opened).await
            {
                tracing::warn!(
                    %abort,
                    upload = %session.id,
                    "could not abort a multipart upload a failed PATCH opened"
                );
            }
            Err(error)
        }
    }
}

/// The body of [`patch_stream`], writing into `next`. `session` is the state before this PATCH.
async fn append<S, B, E>(
    store: &S,
    session: &ResumableSession,
    next: &mut ResumableSession,
    body: B,
    class: StorageClass,
) -> std::result::Result<(), StreamError<E>>
where
    S: ResumableStore + ?Sized,
    B: futures::Stream<Item = std::result::Result<Bytes, E>>,
{
    use futures::StreamExt as _;

    let tail_key = next.tail_key()?;
    let mut received = 0u64;
    // The tail first, then the body — order is the whole correctness question here. Read only once a
    // byte has arrived, so an empty PATCH costs no request.
    let mut buffer = BytesMut::new();
    let mut started = false;

    let mut body = std::pin::pin!(body);
    while let Some(frame) = body.next().await {
        let frame = frame.map_err(StreamError::Body)?;
        if frame.is_empty() {
            continue;
        }
        if let Some(declared) = next.declared_length {
            let would_be = session
                .offset
                .saturating_add(received)
                .saturating_add(frame.len() as u64);
            if would_be > declared {
                // Refused before these bytes are written, and before anything is recorded: an
                // over-long chunk applied in part would leave the offset ahead of what the client
                // believes it sent.
                return Err(StreamError::Store(Error::Backend(format!(
                    "upload {} declared {declared} bytes; this chunk would take it to {would_be}",
                    session.id
                ))));
            }
        }

        if !started {
            buffer = read_tail(store, session, &tail_key).await?;
            started = true;
        }
        buffer.extend_from_slice(&frame);
        received += frame.len() as u64;

        if buffer.len() >= STREAM_PART_BYTES {
            // Uploaded as soon as it is a legal part, so what is held is bounded by this constant
            // rather than by the size of the chunk.
            let part = buffer.split().freeze();
            upload_parts(store, next, part, class).await?;
        }
    }

    if !started {
        // Nothing arrived: nothing to write, and the offset stands.
        return Ok(());
    }
    let rest = buffer.freeze();

    if rest.len() >= MIN_PART_SIZE {
        // Large enough to be a legal part. Uploaded whole rather than split at exactly 5 MiB:
        // any size between the minimum and 5 GiB is legal, and fewer parts means fewer
        // requests and a shorter completion list.
        upload_parts(store, next, rest, class).await?;
        next.tail_len = 0;
    } else if !rest.is_empty() {
        next.tail_len = rest.len() as u64;
        store.put(&tail_key, rest, class).await?;
    } else {
        // Everything, the old tail included, went out in parts.
        next.tail_len = 0;
    }
    if session.tail_len > 0 && next.tail_len == 0 {
        store.delete(&tail_key).await?;
    }

    next.offset = session.offset + received;
    Ok(())
}

/// The bytes parked in the tail object, checked against what the session says is there.
async fn read_tail<S: ResumableStore + ?Sized>(
    store: &S,
    session: &ResumableSession,
    tail_key: &Key,
) -> Result<BytesMut> {
    if session.tail_len == 0 {
        return Ok(BytesMut::new());
    }
    // Bounded: a tail is always under `MIN_PART_SIZE`, or it would have been uploaded as a part.
    let existing = store.get(tail_key, None).await?.into_bytes(tail_key)?;
    if existing.len() as u64 != session.tail_len {
        // The session and the store disagree. Continuing would assemble the wrong bytes,
        // and a wrong object under a content-addressed key is worse than a failed upload.
        return Err(Error::Backend(format!(
            "upload {}: tail object is {} bytes but the session records {} — refusing to \
             assemble from inconsistent state",
            session.id,
            existing.len(),
            session.tail_len
        )));
    }
    Ok(BytesMut::from(existing.as_ref()))
}

/// Uploads `buffer` as one or more parts, opening the multipart upload if needed.
async fn upload_parts<S: ResumableStore + ?Sized>(
    store: &S,
    session: &mut ResumableSession,
    buffer: Bytes,
    class: StorageClass,
) -> Result<()> {
    let key = session.staging_key()?;
    let upload_id = match &session.s3_upload_id {
        Some(id) => id.clone(),
        None => {
            let id = store.begin_resumable(&key, class).await?;
            session.s3_upload_id = Some(id.clone());
            id
        }
    };

    // A single PATCH above 5 GiB is not realistic, but the split costs nothing and the
    // alternative is a request the backend rejects.
    let mut offset = 0usize;
    while offset < buffer.len() {
        let end = (offset + MAX_PART).min(buffer.len());
        let slice = buffer.slice(offset..end);
        let number = i32::try_from(session.parts.len() + 1)
            .map_err(|_| Error::Backend("part count overflowed".into()))?;
        let etag = store
            .upload_resumable_part(&key, &upload_id, number, slice)
            .await?;
        session.parts.push(PartRecord { number, etag });
        offset = end;
    }
    Ok(())
}

/// S3's maximum part size.
const MAX_PART: usize = 5 * 1024 * 1024 * 1024;

/// Assembles the upload and returns the staging key it landed at.
///
/// The caller then hashes and promotes it to a content-addressed key (`content::promote`).
pub async fn complete<S: ResumableStore + ?Sized>(
    store: &S,
    session: &mut ResumableSession,
    class: StorageClass,
) -> Result<Key> {
    session.require_active()?;
    if let Some(declared) = session.declared_length
        && session.offset != declared
    {
        // The session stays Active: the client may still send the rest. Marking it failed
        // here would turn a slow upload into a lost one.
        return Err(Error::Backend(format!(
            "upload {} has {} of {declared} declared bytes",
            session.id, session.offset
        )));
    }
    if session.offset == 0 {
        return Err(Error::Backend(format!(
            "upload {} has no bytes",
            session.id
        )));
    }

    let key = session.staging_key()?;
    let tail_key = session.tail_key()?;

    match &session.s3_upload_id {
        // Everything still fits in the tail: one copy, no multipart upload at all. A 12-byte
        // asset should not cost a create/upload/complete round trip.
        None => {
            store.copy(&tail_key, &key, session.tail_len, class).await?;
            store.delete(&tail_key).await?;
            session.tail_len = 0;
        }
        Some(upload_id) => {
            let mut parts = session.parts.clone();
            if session.tail_len > 0 {
                // The final part may be any size, which is the only reason a sub-minimum tail
                // can be flushed at all.
                let tail = store.get(&tail_key, None).await?.into_bytes(&tail_key)?;
                let number = i32::try_from(parts.len() + 1)
                    .map_err(|_| Error::Backend("part count overflowed".into()))?;
                let etag = store
                    .upload_resumable_part(&key, upload_id, number, tail)
                    .await?;
                parts.push(PartRecord { number, etag });
            }
            store.finish_resumable(&key, upload_id, &parts).await?;
            if session.tail_len > 0 {
                store.delete(&tail_key).await?;
                session.tail_len = 0;
            }
            session.parts = parts;
        }
    }

    session.status = SessionStatus::Completed;
    Ok(key)
}

/// Abandons the upload, leaving nothing billable behind.
///
/// Idempotent: terminating an already-terminated session succeeds, so a retried cleanup does
/// not fail.
pub async fn terminate<S: ResumableStore + ?Sized>(
    store: &S,
    session: &mut ResumableSession,
) -> Result<()> {
    if matches!(session.status, SessionStatus::Terminated) {
        return Ok(());
    }
    let key = session.staging_key()?;
    if let Some(upload_id) = &session.s3_upload_id {
        // Parts already uploaded are billed until the upload is aborted or a lifecycle rule
        // expires it, so this is the call that actually stops the meter.
        store.abort_resumable(&key, upload_id).await?;
    }
    store.delete(&session.tail_key()?).await?;
    store.delete(&key).await?;
    session.tail_len = 0;
    session.parts.clear();
    session.s3_upload_id = None;
    session.status = SessionStatus::Terminated;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_session_starts_at_zero_and_active() {
        let s = ResumableSession::new("abc".into(), Uuid::nil(), Some(10));
        assert_eq!(s.offset, 0);
        assert_eq!(s.status, SessionStatus::Active);
        assert_eq!(s.remaining(), Some(10));
    }

    #[test]
    fn a_deferred_length_has_no_remaining_count() {
        let s = ResumableSession::new("abc".into(), Uuid::nil(), None);
        assert_eq!(
            s.remaining(),
            None,
            "TUS Upload-Defer-Length means the total is genuinely unknown, not zero"
        );
    }

    #[test]
    fn the_tail_key_is_distinct_from_the_staging_key() {
        let s = ResumableSession::new("abc".into(), Uuid::nil(), None);
        assert_ne!(
            s.staging_key().expect("key").as_str(),
            s.tail_key().expect("key").as_str(),
            "assembling into the tail's own key would overwrite the remainder mid-upload"
        );
    }
}
