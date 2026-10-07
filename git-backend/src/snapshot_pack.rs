// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Publishes protected Git packs for snapshots and history rewrites.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use futures::{AsyncRead, AsyncReadExt as _};
use gix::hash::ObjectId;
use gix_pack::data::output;
use jj_core::backend::{BackendError, BackendResult, FileId};
use jj_local_util::lock::FileLock;
use tempfile::TempDir;

use crate::git_backend::GitBackend;

/// Minimum distinct new blobs in a snapshot pack.
pub const MIN_BLOBS: usize = 64;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const KEEP_MARKER: &[u8] = b"kk snapshot publication\n";

#[derive(Default)]
pub(crate) struct State {
    keeps: Mutex<Vec<Keep>>,
}

impl State {
    pub(crate) fn published(&self) -> usize {
        self.keeps.lock().unwrap().len()
    }
}

fn pack_path(repo: &Path, id: ObjectId, extension: &str) -> PathBuf {
    repo.join("objects/pack")
        .join(format!("pack-{id}.{extension}"))
}

/// Buffers Git blobs, including cleaned LFS pointers, for one snapshot attempt.
pub struct Batch<'a> {
    backend: &'a GitBackend,
    state: &'a State,
    objects: Mutex<Pending>,
}

#[derive(Default)]
struct Pending {
    blobs: BTreeMap<ObjectId, Vec<u8>>,
    bytes: usize,
}

impl Pending {
    fn fits(&self, size: usize) -> bool {
        self.bytes.saturating_add(size) <= MAX_BYTES && self.blobs.len() < 8192
    }
}

impl<'a> Batch<'a> {
    pub(crate) fn new(backend: &'a GitBackend, state: &'a State) -> Self {
        Self {
            backend,
            state,
            objects: Mutex::new(Pending::default()),
        }
    }

    /// Returns the blob ID after retaining its converted contents or writing it normally.
    pub async fn stage(&self, input: impl AsyncRead + Send + Unpin) -> BackendResult<FileId> {
        self.stage_inner(input, false).await
    }

    /// Conversions can span the whole tree. Publish full segments as the scan proceeds.
    pub async fn stage_lfs_conversion(
        &self,
        input: impl AsyncRead + Send + Unpin,
    ) -> BackendResult<FileId> {
        self.stage_inner(input, true).await
    }

    async fn stage_inner(
        &self,
        mut input: impl AsyncRead + Send + Unpin,
        flush_full: bool,
    ) -> BackendResult<FileId> {
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).await.map_err(write_error)?;
        let oid = gix::objs::compute_hash(
            self.backend.snapshot_blob_hash(),
            gix::objs::Kind::Blob,
            &bytes,
        )
        .map_err(write_error)?;
        let mut pending = self.objects.lock().unwrap();
        if !pending.blobs.contains_key(&oid) {
            if flush_full
                && bytes.len() <= MAX_BYTES
                && pending.blobs.len() >= MIN_BLOBS
                && !pending.fits(bytes.len())
            {
                self.write_pending(std::mem::take(&mut *pending))?;
            }
            if pending.fits(bytes.len()) {
                pending.bytes += bytes.len();
                pending.blobs.insert(oid, bytes);
            } else {
                drop(pending);
                self.backend.write_blob_with_id(&bytes, "file", oid)?;
            }
        }
        Ok(FileId::from_bytes(oid.as_bytes()))
    }

    /// Makes every staged blob visible through the standard Git object store.
    pub fn finish(mut self) -> BackendResult<()> {
        let pending = std::mem::take(self.objects.get_mut().unwrap());
        self.write_pending(pending)
    }

    fn write_pending(&self, pending: Pending) -> BackendResult<()> {
        let mut blobs = pending.blobs;
        if blobs.len() >= MIN_BLOBS {
            let repo = self.backend.git_repo();
            // Search one view of the indexes. A concurrent insertion of identical bytes is harmless.
            blobs.retain(|oid, bytes| {
                if repo.objects.exists_without_refresh(oid) {
                    crate::lfs_state::record_existing_blob(self.backend, *oid, bytes);
                    false
                } else {
                    true
                }
            });
            if blobs.len() >= MIN_BLOBS {
                match publish(self.backend, self.state, blob_entries(&blobs)) {
                    Ok(()) => {
                        for (oid, bytes) in blobs {
                            crate::lfs_state::record_blob(self.backend, oid.as_bytes(), &bytes);
                        }
                        return Ok(());
                    }
                    Err(error) => tracing::debug!(%error, "Writing snapshot blobs individually"),
                }
            }
        }
        for (oid, bytes) in blobs {
            self.backend.write_blob_with_id(&bytes, "file", oid)?;
        }
        Ok(())
    }
}

fn write_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> BackendError {
    BackendError::WriteObject {
        object_type: "file",
        source: error.into(),
    }
}

#[tracing::instrument(skip_all, level = "trace")]
pub(crate) fn publish<'a>(
    backend: &GitBackend,
    state: &State,
    objects: impl ExactSizeIterator<Item = (ObjectId, gix::objs::Kind, &'a [u8])>,
) -> io::Result<()> {
    let count = objects.len();
    if count == 0 {
        return Ok(());
    }
    let repo = backend.git_repo_path();
    let kind = backend.snapshot_blob_hash();
    let directory = repo.join("objects/pack");
    fs::create_dir_all(&directory)?;
    let temp = TempDir::new_in(&directory)?;
    let pack = temp.path().join("input");
    let mut file = BufWriter::new(File::create(&pack)?);
    let output = RefCell::default();
    for entry in output::bytes::FromEntriesIter::new(
        compressed_entries(objects, &output),
        &mut file,
        u32::try_from(count).map_err(io::Error::other)?,
        gix_pack::data::Version::V2,
        kind,
    ) {
        entry.map_err(io::Error::other)?;
    }
    file.flush()?;
    drop(file);

    let outcome = gix_pack::Bundle::write_to_directory(
        &mut BufReader::new(File::open(pack)?),
        Some(temp.path()),
        &mut gix::progress::Discard,
        &AtomicBool::new(false),
        None::<gix::Repository>,
        kind,
        Default::default(),
    )
    .map_err(|err| io::Error::other(format!("Index Git pack: {err:?}")))?;
    let pack = outcome.data_path.expect("pack output directory");
    let idx = outcome.index_path.expect("pack output directory");
    let pack_id = outcome.index.data_hash;
    let keep = Keep::acquire(repo, pack_id)?;
    File::open(&pack)?.sync_all()?;
    File::open(&idx)?.sync_all()?;
    install(&pack, &pack_path(repo, pack_id, "pack"))?;
    install(&idx, &pack_path(repo, pack_id, "idx"))?;
    #[cfg(unix)]
    File::open(&directory)?.sync_all()?;
    state.keeps.lock().unwrap().push(keep);

    Ok(())
}

struct CompressedOutput<'a>(&'a RefCell<Vec<u8>>);

impl io::Write for CompressedOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn blob_entries(
    blobs: &BTreeMap<ObjectId, Vec<u8>>,
) -> impl ExactSizeIterator<Item = (ObjectId, gix::objs::Kind, &[u8])> {
    blobs
        .iter()
        .map(|(&id, bytes)| (id, gix::objs::Kind::Blob, bytes.as_slice()))
}

fn compressed_entries<'a>(
    objects: impl Iterator<Item = (ObjectId, gix::objs::Kind, &'a [u8])>,
    output: &RefCell<Vec<u8>>,
) -> impl Iterator<Item = gix::Result<Vec<output::Entry>>> {
    use gix::error::{ResultExt as _, message};

    let mut compressor = gix_zlib::stream::deflate::Write::new(
        CompressedOutput(output),
        gix_zlib::Compression::BEST_SPEED,
    );
    objects.map(move |(id, kind, mut bytes)| {
        let decompressed_size = bytes.len();
        io::copy(&mut bytes, &mut compressor)
            .or_raise(|| message("Failed to compress pack entry"))?;
        compressor
            .flush()
            .or_raise(|| message("Failed to finish compressing pack entry"))?;
        let compressed_data = output.take();
        compressor.reset();
        Ok(vec![output::Entry {
            id,
            kind: output::entry::Kind::Base(kind),
            decompressed_size,
            compressed_data,
        }])
    })
}

fn install(source: &Path, target: &Path) -> io::Result<()> {
    match fs::hard_link(source, target) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

struct Keep {
    path: PathBuf,
    _lock: FileLock,
}

impl Keep {
    fn acquire(repo: &Path, id: ObjectId) -> io::Result<Self> {
        let path = pack_path(repo, id, "keep");
        let lock = FileLock::try_lock(pack_path(repo, id, "kk-keep-lock"))
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("Snapshot pack is being published"))?;
        let mut file = File::create_new(&path)?;
        let keep = Self { path, _lock: lock };
        file.write_all(KEEP_MARKER)?;
        file.sync_all()?;
        Ok(keep)
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.path));
    }
}

pub(crate) fn reap_abandoned_keeps(repo: &Path) {
    if let Ok(entries) = fs::read_dir(repo.join("objects/pack")) {
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().is_none_or(|ext| ext != "keep") {
                continue;
            }
            if let Ok(Some(_lock)) = FileLock::try_lock(path.with_extension("kk-keep-lock"))
                && let Ok(file) = File::open(&path)
            {
                let mut marker = Vec::new();
                if file
                    .take(KEEP_MARKER.len() as u64 + 1)
                    .read_to_end(&mut marker)
                    .is_ok()
                    && marker == KEEP_MARKER
                {
                    drop(fs::remove_file(path));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reused_compressor_emits_independent_identical_entries() {
        let mut state = 0x4a25b513_u32;
        let incompressible = (0..73_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>();
        for kind in [gix::hash::Kind::Sha1, gix::hash::Kind::Sha256] {
            let blobs = [
                Vec::new(),
                b"first short entry".to_vec(),
                vec![b'Z'; 95_000],
                incompressible.clone(),
                b"last short entry".to_vec(),
            ]
            .into_iter()
            .map(|data| {
                let id = gix::objs::compute_hash(kind, gix::objs::Kind::Blob, &data).unwrap();
                (id, data)
            })
            .collect::<BTreeMap<_, _>>();
            let output = RefCell::default();
            let entries = compressed_entries(blob_entries(&blobs), &output)
                .collect::<gix::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(entries.len(), blobs.len());
            for (actual, (&id, data)) in entries.into_iter().zip(&blobs) {
                let expected = output::Entry::from_data(
                    &output::Count::from_data(id, None),
                    &gix::objs::Data {
                        kind: gix::objs::Kind::Blob,
                        data,
                        object_hash: kind,
                    },
                    gix_zlib::Compression::BEST_SPEED,
                )
                .unwrap();
                assert_eq!(actual, [expected]);
            }
        }
    }

    use futures::executor::block_on;
    use gix::hash::Kind;
    use jj_core::object_id::ObjectId as _;

    use super::*;
    use crate::git_backend::GitBackendSettings;
    use crate::tests::{TestResult, new_temp_dir};

    fn settings() -> GitBackendSettings {
        GitBackendSettings {
            git_executable: "git".into(),
            write_change_id_header: true,
            user_name: "Test".into(),
            user_email: "test@example.invalid".into(),
        }
    }

    async fn stage(backend: &GitBackend, count: usize) -> BackendResult<Vec<(FileId, String)>> {
        let batch = backend.snapshot_blob_batch();
        let mut objects = Vec::new();
        for i in 0..count {
            let contents = format!("ordinary blob {i}");
            let id = batch.stage(contents.as_bytes()).await?;
            // Repeated inputs do not count toward the batch threshold.
            assert_eq!(id, batch.stage(contents.as_bytes()).await?);
            objects.push((id, contents));
        }
        batch.finish()?;
        Ok(objects)
    }

    #[test]
    fn threshold_and_standard_readability() -> TestResult {
        for (count, kind) in [(63, Kind::Sha1), (64, Kind::Sha1), (65, Kind::Sha256)] {
            let dir = new_temp_dir();
            let backend = GitBackend::init_internal(&settings(), dir.path(), kind)?;
            let objects = block_on(stage(&backend, count))?;
            let git_dir = backend.git_repo_path();
            let packs = fs::read_dir(git_dir.join("objects/pack"))?
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "idx"))
                .count();
            assert_eq!(packs, usize::from(count >= MIN_BLOBS));
            let git = gix::open(git_dir)?;
            for (id, expected) in &objects {
                let packed_id = ObjectId::try_from(id.as_bytes())?;
                assert_eq!(git.find_blob(packed_id)?.data, expected.as_bytes());
            }
        }
        Ok(())
    }

    #[test]
    fn abandoned_batch_and_budget_fallback() -> TestResult {
        let dir = new_temp_dir();
        let backend = GitBackend::init_internal(&settings(), dir.path(), Kind::Sha1)?;
        let batch = backend.snapshot_blob_batch();
        let discarded = block_on(batch.stage(&b"discarded"[..]))?;
        drop(batch);
        assert!(
            backend
                .git_repo()
                .try_find_object(ObjectId::try_from(discarded.as_bytes())?)?
                .is_none()
        );

        let batch = backend.snapshot_blob_batch();
        let oversized = vec![b'x'; MAX_BYTES + 1];
        let id = block_on(batch.stage(oversized.as_slice()))?;
        drop(batch);
        let oid = ObjectId::try_from(id.as_bytes())?;
        assert_eq!(backend.git_repo().find_blob(oid)?.data, oversized);
        Ok(())
    }

    #[test]
    fn converted_blobs_publish_full_segments_at_the_byte_limit() -> TestResult {
        let dir = new_temp_dir();
        let backend = GitBackend::init_internal(&settings(), dir.path(), Kind::Sha1)?;
        let batch = backend.snapshot_blob_batch();
        let mut ids = Vec::new();
        for i in 0..=MIN_BLOBS {
            let bytes = vec![i as u8; MAX_BYTES / MIN_BLOBS];
            ids.push(block_on(batch.stage_lfs_conversion(bytes.as_slice()))?);
        }

        let git = gix::open(backend.git_repo_path())?;
        for (i, id) in ids[..MIN_BLOBS].iter().enumerate() {
            let oid = ObjectId::try_from(id.as_bytes())?;
            assert_eq!(
                git.find_blob(oid)?.data,
                vec![i as u8; MAX_BYTES / MIN_BLOBS]
            );
        }
        let last = ObjectId::try_from(ids[MIN_BLOBS].as_bytes())?;
        assert!(git.try_find_object(last)?.is_none());
        batch.finish()?;
        assert_eq!(
            git.find_blob(last)?.data,
            vec![MIN_BLOBS as u8; MAX_BYTES / MIN_BLOBS]
        );
        Ok(())
    }

    #[test]
    fn live_pack_protection_survives_gc_cleanup() -> TestResult {
        let dir = new_temp_dir();
        let repo = dir.path();
        fs::create_dir_all(repo.join("objects/pack"))?;
        let id = Kind::Sha1.null_ref().to_owned();
        let other = gix::objs::compute_hash(Kind::Sha1, gix::objs::Kind::Blob, b"external")?;
        let path = pack_path(repo, id, "keep");
        let external = pack_path(repo, other, "keep");
        fs::write(&external, b"external keep")?;
        let live = Keep::acquire(repo, id)?;
        reap_abandoned_keeps(repo);
        assert!(path.is_file());
        drop(live);
        assert!(!path.exists());
        fs::write(&path, KEEP_MARKER)?;
        reap_abandoned_keeps(repo);
        assert!(!path.exists());
        assert!(external.is_file());
        Ok(())
    }
}
