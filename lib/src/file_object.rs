// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Reads logical file contents, resolving Git LFS pointers through the local cache.

use std::io;
use std::pin::Pin;
use std::sync::Arc;

use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::io::AllowStdIo;
use jj_core::lfs_pointer::POINTER_LIMIT;

use crate::backend::BackendError;
use crate::backend::FileId;
use crate::git::UnexpectedGitBackendError;
use crate::git::get_git_backend;
use crate::lfs::Cache;
use crate::lfs::Pointer;
use crate::object_id::ObjectId as _;
use crate::repo_path::RepoPath;
use crate::store::Store;

/// Failure to resolve or read a logical file object.
#[derive(Debug, thiserror::Error)]
pub enum FileObjectError {
    /// The repository does not use Git storage.
    #[error(transparent)]
    BackendType(#[from] UnexpectedGitBackendError),
    /// The stored file object could not be read.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// The LFS payload is not cached locally.
    #[error("LFS payload {oid} for file object {id} is missing locally")]
    MissingLfs {
        /// File blob containing the pointer.
        id: String,
        /// SHA-256 of the missing payload.
        oid: String,
    },
    /// The pointer requires unsupported LFS extensions.
    #[error("Unsupported LFS extensions in file object {id}")]
    UnsupportedLfs {
        /// File blob containing the pointer.
        id: String,
    },
    /// Reading the pointer or opening and verifying its payload failed.
    #[error("Failed to read file object {id}: {source}")]
    Read {
        /// File blob being read.
        id: String,
        /// Underlying I/O or payload verification error.
        #[source]
        source: io::Error,
    },
}

/// A file blob with a logical size and optional LFS payload reference.
///
/// Loading and querying metadata do not access payloads or download content.
pub struct FileObject {
    store: Arc<Store>,
    id: FileId,
    size: u64,
    pointer: Option<Pointer>,
}

impl FileObject {
    /// Resolves a full file blob ID, recognizing LFS by its stored contents.
    pub async fn load(store: Arc<Store>, id: FileId) -> Result<Self, FileObjectError> {
        let size = get_git_backend(&store)?.file_size(&id)?;
        let pointer = if size < POINTER_LIMIT {
            let mut reader = store.read_file(RepoPath::root(), &id).await?;
            let mut bytes = Vec::new();
            reader
                .read_to_end(&mut bytes)
                .await
                .map_err(|source| FileObjectError::Read {
                    id: id.hex(),
                    source,
                })?;
            Pointer::parse(&bytes)
        } else {
            None
        };

        Ok(Self {
            store,
            id,
            size: pointer.as_ref().map_or(size, |pointer| pointer.size),
            pointer,
        })
    }

    /// Returns the content size, or an LFS pointer's declared payload size.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns whether the stored blob is a recognized LFS pointer.
    pub fn is_lfs(&self) -> bool {
        self.pointer.is_some()
    }

    /// Opens logical contents, requiring a locally cached, verified LFS payload.
    ///
    /// Missing payloads and unsupported extensions never fall back to pointer text.
    pub async fn read(&self) -> Result<Pin<Box<dyn AsyncRead + Send>>, FileObjectError> {
        let Some(pointer) = &self.pointer else {
            return Ok(self.store.read_file(RepoPath::root(), &self.id).await?);
        };
        if !pointer.can_materialize() {
            return Err(FileObjectError::UnsupportedLfs { id: self.id.hex() });
        }

        let backend = get_git_backend(&self.store)?;
        let file = Cache::from_backend(backend)
            .and_then(|cache| cache.open(pointer))
            .map_err(|source| FileObjectError::Read {
                id: self.id.hex(),
                source,
            })?
            .ok_or_else(|| FileObjectError::MissingLfs {
                id: self.id.hex(),
                oid: pointer.oid.to_string(),
            })?;
        Ok(Box::pin(AllowStdIo::new(file)))
    }
}
