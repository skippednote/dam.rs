//! An object copied to a local file, so a stage can read it without holding it.
//!
//! Scanning, verifying credentials and deriving all need the whole of an original, and an original can be a
//! multi-GB video master. They used to take it from `BlobStore::get`, which returns the body as one buffer, so
//! one large upload was enough to OOM-kill a worker and strand every other job it had claimed. A spool holds
//! the object on disk instead: written through [`dam_store::BlobStore::download`], which holds one window at a
//! time, and read back by path or by a reader that holds one chunk.
//!
//! The file lives in its own temporary directory and goes when the spool is dropped, so a job that fails half
//! way leaves nothing behind for anybody to clean.

use crate::{Error, Result};
use dam_store::{BlobStore, Key};
use std::path::{Path, PathBuf};

/// One object, on local disk for as long as this value lives.
#[derive(Debug)]
pub(crate) struct Spool {
    // Held for its `Drop`, which removes the directory and the file in it.
    _dir: tempfile::TempDir,
    path: PathBuf,
    size: u64,
}

impl Spool {
    /// Copies `key` from `store` into a new temporary file.
    ///
    /// An archived object is the store's `NotRestored` error, which is transient: a restore may be under way,
    /// and reading "cold" as "empty" would scan, verify or render nothing and call it done.
    pub(crate) async fn download<S: BlobStore + ?Sized>(store: &S, key: &Key) -> Result<Self> {
        // A local failure here (no temp space, a full disk) is the worker's problem rather than the file's,
        // and another attempt — possibly on another worker — is the right response to it.
        let dir = tempfile::tempdir()
            .map_err(|e| Error::Transient(format!("creating a spool directory: {e}")))?;
        let path = dir.path().join("object");
        let mut file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| Error::Transient(format!("creating the spool file: {e}")))?;

        let size = store.download(key, &mut file).await?.into_written(key)?;

        Ok(Self {
            _dir: dir,
            path,
            size,
        })
    }

    /// Where the bytes are. Valid until the spool is dropped.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// How many bytes were spooled.
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// A fresh reader over the whole file, from the start.
    pub(crate) async fn open(&self) -> Result<tokio::fs::File> {
        tokio::fs::File::open(&self.path)
            .await
            .map_err(|e| Error::Transient(format!("reopening the spool file: {e}")))
    }
}
