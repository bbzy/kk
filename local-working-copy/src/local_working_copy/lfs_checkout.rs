// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::fs::Metadata;
use std::io;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use futures::StreamExt as _;
use prost::Message as _;
use tempfile::NamedTempFile;

use super::ExecBit;
use super::FileState;
use super::TreeState;
use super::checkout_error_for_mtime_out_of_range;
use super::reject_reserved_existing_path;
use jj_core::backend::TreeValue;
use jj_git_backend::git_backend::GitBackend;
use crate::lfs::Cache;
use crate::lfs::Pointer;
use crate::lfs::WorkingCopyConversion;
use jj_core::matchers::IntersectionMatcher;
use jj_core::matchers::Matcher;
use jj_core::matchers::Visit;
use crate::protos::local_working_copy as proto;
use crate::repo_attributes::AttributeSource;
use crate::repo_attributes::RepositoryAttributes;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::CheckoutStats;

/// Derived from the recorded tree and the working files, saved with TreeState.
#[derive(Default)]
pub(super) struct PendingLfsCheckout {
    files: BTreeMap<RepoPathBuf, PendingLfsFile>,
    encoded: Option<Vec<u8>>,
}

#[derive(PartialEq)]
struct PendingLfsFile {
    bytes: Vec<u8>,
    pointer: Pointer,
}

impl PendingLfsCheckout {
    pub(super) fn is_encoded(&self) -> bool {
        self.encoded.is_some()
    }

    pub(super) fn take_encoded(&mut self) -> Option<Vec<u8>> {
        self.encoded.take()
    }

    pub(super) fn restore_encoded(&mut self, bytes: Vec<u8>) {
        self.encoded = Some(bytes);
    }

    /// Known records can be reconstructed from the saved tree after cache loss.
    /// Preserve unrecognized wire fields in the authoritative state verbatim.
    pub(super) fn can_rebuild(bytes: &[u8]) -> bool {
        fn known_fields(mut bytes: &[u8], entry: bool) -> bool {
            while !bytes.is_empty() {
                let Ok((tag, prost::encoding::WireType::LengthDelimited)) =
                    prost::encoding::decode_key(&mut bytes)
                else {
                    return false;
                };
                if tag != 1 && !(entry && tag == 2) {
                    return false;
                }
                let Some(len) = prost::encoding::decode_varint(&mut bytes)
                    .ok()
                    .and_then(|len| usize::try_from(len).ok())
                else {
                    return false;
                };
                let Some((value, rest)) = bytes.split_at_checked(len) else {
                    return false;
                };
                if !entry && !known_fields(value, true) {
                    return false;
                }
                bytes = rest;
            }
            true
        }
        known_fields(bytes, false)
    }

    pub(super) fn from_encoded(bytes: Vec<u8>) -> Self {
        Self {
            encoded: (!bytes.is_empty()).then_some(bytes),
            ..Self::default()
        }
    }

    fn decode(&mut self) -> bool {
        let Some(bytes) = self.encoded.take() else {
            return true;
        };
        let Some(decoded) = proto::PendingLfsCheckout::decode(bytes.as_slice())
            .ok()
            .and_then(Self::from_proto)
        else {
            return false;
        };
        *self = decoded;

        true
    }

    fn from_proto(value: proto::PendingLfsCheckout) -> Option<Self> {
        let mut entries = Vec::with_capacity(value.files.len());
        for entry in value.files {
            let path = RepoPathBuf::from_internal_string(entry.path).ok()?;
            for component in path.components() {
                component.to_fs_name().ok()?;
            }
            if path.is_root() || crate::lfs_manifest::is_control_file(&path) {
                return None;
            }
            let pointer = Pointer::parse(&entry.pointer)?;
            entries.push((
                path,
                PendingLfsFile {
                    bytes: entry.pointer,
                    pointer,
                },
            ));
        }
        let count = entries.len();
        let files = BTreeMap::from_iter(entries);
        (files.len() == count).then_some(Self {
            files,
            encoded: None,
        })
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        if let Some(bytes) = &self.encoded {
            return bytes.clone();
        }
        proto::PendingLfsCheckout {
            files: self
                .files
                .iter()
                .map(|(path, file)| proto::PendingLfsFile {
                    path: path.as_internal_file_string().to_owned(),
                    pointer: file.bytes.clone(),
                })
                .collect(),
        }
        .encode_to_vec()
    }
}

/// Retains the on-disk representation of a tracked LFS path during checkout.
pub(super) fn retain_materialization(
    store: &jj_core::store::Store,
    cache: &Cache,
    before: &jj_core::backend::MergedTreeValue,
    file: &mut jj_core::conflicts::MaterializedFileValue,
    disk_path: &Path,
) -> Result<Option<Metadata>, CheckoutError> {
    let Some(TreeValue::File { id, .. }) = before.as_normal() else {
        return Ok(None);
    };
    reject_reserved_existing_path(disk_path)?;
    let metadata = match disk_path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(super::checkout_error_for_stat_error(err, disk_path)),
    };
    let read_pointer = |id| {
        crate::lfs::state::small_contents(store, id).map_err(|err| CheckoutError::Other {
            message: format!("Failed to read LFS pointer for {}", disk_path.display()),
            err: err.into(),
        })
    };
    let Some(previous) = read_pointer(id)?.and_then(|bytes| Pointer::parse(&bytes)) else {
        return Ok(None);
    };
    if metadata.len() != previous.size {
        return Ok(None);
    }
    if metadata.len() < jj_core::lfs_pointer::POINTER_LIMIT {
        let mut bytes = Vec::new();
        open_working_file(disk_path)
            .and_then(|file| {
                file.take(jj_core::lfs_pointer::POINTER_LIMIT)
                    .read_to_end(&mut bytes)
            })
            .map_err(|err| super::checkout_error_for_stat_error(err, disk_path))?;
        if Pointer::parse(&bytes).is_some() {
            return Ok(None);
        }
    }

    let Some(target) = read_pointer(&file.id)?.and_then(|bytes| Pointer::parse(&bytes)) else {
        return Ok(None);
    };
    if target.can_materialize() && previous.oid == target.oid && previous.size == target.size {
        return Ok(Some(metadata));
    }

    match cache.open(&target) {
        Ok(Some(payload)) => file.reader = Box::pin(futures::io::AllowStdIo::new(payload)),
        Ok(None) => warn_unavailable(
            disk_path,
            "object missing or unsupported in the local LFS cache",
        ),
        Err(err) => warn_unavailable(disk_path, err),
    }
    Ok(None)
}

pub(super) fn open_working_file(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::Mode;
        use rustix::fs::OFlags;

        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        Ok(fs::File::from(rustix::fs::open(
            path,
            flags,
            Mode::empty(),
        )?))
    }
    #[cfg(not(unix))]
    fs::File::open(path)
}

fn warn_unavailable(path: &Path, reason: impl std::fmt::Display) {
    tracing::warn!(
        target: "kk_lfs_checkout",
        "Kept LFS pointer at {}: {reason}",
        path.display()
    );
}

enum Materialization {
    Pending,
    Obsolete,
    Restored(Metadata),
}

impl TreeState {
    /// Rechecks the selected paths, preserving pending entries outside the scope.
    /// Returns whether the derived state changed, even if no files were restored.
    async fn refresh_pending_lfs(
        &mut self,
        matcher: &dyn Matcher,
    ) -> Result<bool, CheckoutError> {
        let sparse_matcher = self.sparse_matcher();
        let candidates = IntersectionMatcher::new(matcher, sparse_matcher.as_ref());
        let mut discovered = BTreeMap::new();
        if self.store.backend_impl::<GitBackend>().is_some() && !candidates.visit(RepoPath::root()).is_nothing()
        {
            let attributes = RepositoryAttributes::load(
                &self.working_copy_path,
                &self.tree,
                AttributeSource::Revision,
                &candidates,
            )
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to read LFS checkout attributes".to_owned(),
                err: err.into(),
            })?;
            let lfs = WorkingCopyConversion::with_attributes(
                &self.store,
                &self.tree,
                Arc::new(attributes),
            )
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to read LFS checkout policies".to_owned(),
                err: err.into(),
            })?
            .expect("Git backend was checked above");
            let paths = if matches!(candidates.visit(RepoPath::root()), Visit::AllRecursively) {
                crate::lfs::state::candidates(&self.tree)
                    .map_err(|err| CheckoutError::Other {
                        message: "Failed to read LFS directory state".to_owned(),
                        err: err.into(),
                    })?
                    .into_iter()
                    .map(|(path, bytes)| (path, Some(bytes)))
                    .collect()
            } else {
                let mut paths = Vec::new();
                let mut entries = self.tree.entries_matching(&candidates);
                while let Some((path, value)) = entries.next().await {
                    if matches!(value?.as_normal(), Some(TreeValue::File { .. })) {
                        paths.push((path, None));
                    }
                }
                paths
            };
            let progress = self.store.progress().start(
                "Checking LFS pointers",
                "files",
                Some(paths.len() as u64),
            );
            for (path, known_bytes) in paths {
                if !lfs.matches(&path).map_err(|err| CheckoutError::Other {
                    message: "Failed to match LFS attributes".to_owned(),
                    err: err.into(),
                })? {
                    progress.advance(1);
                    continue;
                }
                let bytes = if let Some(bytes) =
                    known_bytes.filter(|_| self.tree.tree_ids().is_resolved())
                {
                    bytes
                } else {
                    let value = self.tree.path_value(&path).await?;
                    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
                        progress.advance(1);
                        continue;
                    };
                    crate::lfs::state::small_contents(&self.store, id)
                        .map_err(|err| CheckoutError::Other {
                            message: "Failed to read an LFS pointer".to_owned(),
                            err: err.into(),
                        })?
                        .unwrap_or_default()
                };
                if let Some(pointer) = Pointer::parse(&bytes) {
                    discovered.insert(path, PendingLfsFile { bytes, pointer });
                }
                progress.advance(1);
            }
        }

        let mut changed = self.pending_lfs_checkout.is_none();
        let pending = self
            .pending_lfs_checkout
            .get_or_insert_with(Default::default);
        pending.files.retain(|path, bytes| {
            let keep = sparse_matcher.matches(path)
                && (!matcher.matches(path) || discovered.get(path) == Some(bytes));
            changed |= !keep;
            keep
        });
        for (path, file) in discovered {
            if pending.files.get(&path) != Some(&file) {
                pending.files.insert(path, file);
                changed = true;
            }
        }
        Ok(changed)
    }

    /// Restores only known pending pointers. An initialized empty set is O(1).
    async fn materialize_pending_lfs(
        &mut self,
        matcher: &dyn Matcher,
        best_effort: bool,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let mut stats = CheckoutStats::default();
        let Some(pending) = &self.pending_lfs_checkout else {
            return Ok((stats, false));
        };
        if pending.encoded.is_none() && pending.files.is_empty() {
            return Ok((stats, false));
        }
        let cache = self.store.backend_impl::<GitBackend>()
            .ok_or_else(|| io::Error::other("LFS requires a Git backend"))
            .and_then(Cache::from_backend)
            .map_err(|err| CheckoutError::Other {
                message: "Failed to open LFS cache".to_owned(),
                err: err.into(),
            })?;
        let sparse_matcher = self.sparse_matcher();
        let pending = self.pending_lfs_checkout.as_ref().unwrap();
        let mut finished = Vec::new();
        let mut states = Vec::new();
        let progress = self.store.progress().start(
            "Materializing LFS files",
            "files",
            Some(pending.files.len() as u64),
        );
        for (path, file) in &pending.files {
            if !matcher.matches(path) {
                progress.advance(1);
                continue;
            }
            let PendingLfsFile { bytes, pointer } = file;
            if !sparse_matcher.matches(path) {
                finished.push(path.clone());
                stats.skipped_files += 1;
                progress.advance(1);
                continue;
            }

            let disk_path = path.to_fs_path(&self.working_copy_path)?;
            reject_reserved_existing_path(&disk_path)?;
            let materialize = || -> io::Result<Materialization> {
                // A working-copy lock does not prevent external edits or symlink changes.
                for component in disk_path
                    .ancestors()
                    .take_while(|path| *path != self.working_copy_path)
                {
                    let metadata = match component.symlink_metadata() {
                        Ok(metadata) => metadata,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            return Ok(Materialization::Obsolete);
                        }
                        Err(err) => return Err(err),
                    };
                    if metadata.is_symlink() {
                        return Ok(Materialization::Obsolete);
                    }
                }
                let metadata = disk_path.symlink_metadata()?;
                if !metadata.is_file()
                    || metadata.len() != bytes.len() as u64
                    || fs::read(&disk_path)? != *bytes
                {
                    return Ok(Materialization::Obsolete);
                }
                let mut payload = match cache.open(pointer) {
                    Ok(Some(payload)) => payload,
                    Ok(None) => {
                        if best_effort {
                            warn_unavailable(
                                &disk_path,
                                "object missing or unsupported in the local LFS cache",
                            );
                        }
                        return Ok(Materialization::Pending);
                    }
                    Err(err) if best_effort => {
                        warn_unavailable(&disk_path, err);
                        return Ok(Materialization::Pending);
                    }
                    Err(err) => return Err(err),
                };
                let parent = disk_path.parent().expect("tracked file has a parent");
                let mut temporary = NamedTempFile::new_in(parent)?;
                io::copy(&mut payload, &mut temporary)?;
                temporary
                    .as_file()
                    .set_permissions(metadata.permissions())?;
                // Recheck immediately before the atomic replacement.
                if !disk_path.symlink_metadata()?.is_file() || fs::read(&disk_path)? != *bytes {
                    return Ok(Materialization::Obsolete);
                }
                let file = temporary.persist(&disk_path).map_err(|err| err.error)?;
                Ok(Materialization::Restored(file.metadata()?))
            };
            match materialize().map_err(|err| CheckoutError::Other {
                message: format!(
                    "Failed to materialize LFS content at {}",
                    disk_path.display()
                ),
                err: err.into(),
            })? {
                Materialization::Restored(metadata) => {
                    let mut state = FileState::for_file(
                        ExecBit::new_from_disk(&metadata),
                        metadata.len(),
                        &metadata,
                    )
                    .map_err(|err| checkout_error_for_mtime_out_of_range(err, &disk_path))?;
                    state.conversion_policy = FileState::LFS_POLICY;
                    states.push((path.clone(), state));
                    finished.push(path.clone());
                    stats.updated_files += 1;
                }
                Materialization::Obsolete => {
                    finished.push(path.clone());
                    stats.skipped_files += 1;
                }
                Materialization::Pending => stats.skipped_files += 1,
            }
            progress.advance(1);
        }
        drop(progress);
        let changed = !finished.is_empty();
        let pending = self.pending_lfs_checkout.as_mut().unwrap();
        for path in finished {
            pending.files.remove(&path);
        }
        self.file_states.merge_in(states, &HashSet::new());
        Ok((stats, changed))
    }

    /// Explicit refreshes also discover pointers put back by external writers.
    pub async fn checkout_lfs(
        &mut self,
        matcher: &dyn Matcher,
        best_effort: bool,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let _checkout = self.store.progress().stage("Updating LFS checkout");
        if self
            .pending_lfs_checkout
            .as_mut()
            .is_some_and(|pending| !pending.decode())
        {
            self.pending_lfs_checkout = None;
        }
        // An absent index is not a reason to scan every unrelated directory.
        // Keep a partial discovery local to this request. A later unrestricted
        // checkout must still discover all the other pending pointers.
        let partial = self.pending_lfs_checkout.is_none()
            && !matches!(matcher.visit(RepoPath::root()), Visit::AllRecursively);
        let discovery = self.store.progress().stage("Finding LFS pointers");
        let changed = self.refresh_pending_lfs(matcher).await?;
        drop(discovery);
        let result = self.materialize_pending_lfs(matcher, best_effort).await;
        if partial {
            self.pending_lfs_checkout = None;
        }
        let (stats, materialized) = result?;
        Ok((stats, materialized || (!partial && changed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyTreeState {
        #[prost(message, optional, tag = "9")]
        pending_lfs_checkout: Option<proto::PendingLfsCheckout>,
    }

    #[test]
    fn pending_wire_format_remains_compatible_and_lazy() {
        let bytes = Pointer::new(gix::hash::ObjectId::from_bytes_or_panic(&[1; 32]), 3).encode();
        for files in [
            Vec::new(),
            vec![proto::PendingLfsFile {
                path: "file.bin".to_owned(),
                pointer: bytes,
            }],
        ] {
            let pending = proto::PendingLfsCheckout { files };
            let legacy = LegacyTreeState {
                pending_lfs_checkout: Some(pending.clone()),
            };
            let current = proto::TreeState::decode(legacy.encode_to_vec().as_slice()).unwrap();
            let encoded = current.pending_lfs_checkout.as_ref().unwrap();
            assert!(PendingLfsCheckout::can_rebuild(encoded));
            let mut extended = encoded.clone();
            extended.extend([0x98, 0x06, 0x01]);
            assert!(!PendingLfsCheckout::can_rebuild(&extended));
            if let Some(file) = pending.files.first() {
                let mut entry = file.encode_to_vec();
                entry.extend([0x98, 0x06, 0x01]);
                let mut extended = vec![0x0a];
                prost::encoding::encode_varint(entry.len() as u64, &mut extended);
                extended.extend(entry);
                assert!(!PendingLfsCheckout::can_rebuild(&extended));
            }
            let mut lazy = PendingLfsCheckout::from_encoded(encoded.clone());
            assert!(lazy.files.is_empty());
            assert_eq!(lazy.encoded.is_some(), !pending.files.is_empty());
            assert_eq!(lazy.encode(), pending.encode_to_vec());
            let decoded_legacy =
                LegacyTreeState::decode(current.encode_to_vec().as_slice()).unwrap();
            assert_eq!(decoded_legacy.pending_lfs_checkout, Some(pending.clone()));
            assert!(lazy.decode());
            assert_eq!(lazy.files.len(), pending.files.len());
            assert!(lazy.encoded.is_none());
        }
        let mut invalid = PendingLfsCheckout::from_encoded(vec![0xff]);
        assert!(!PendingLfsCheckout::can_rebuild(&[0xff]));
        assert!(!invalid.decode());
    }
}
