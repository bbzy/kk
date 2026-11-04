// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::fs::Metadata;
use std::io;
use std::sync::Arc;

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
    files: BTreeMap<RepoPathBuf, Vec<u8>>,
}

impl PendingLfsCheckout {
    pub(super) fn from_proto(value: proto::PendingLfsCheckout) -> Option<Self> {
        let mut files = BTreeMap::new();
        for entry in value.files {
            let path = RepoPathBuf::from_internal_string(entry.path).ok()?;
            for component in path.components() {
                component.to_fs_name().ok()?;
            }
            if path.is_root() || crate::lfs_manifest::is_control_file(&path) {
                return None;
            }
            Pointer::parse(&entry.pointer)?;
            if files.insert(path, entry.pointer).is_some() {
                return None;
            }
        }
        Some(Self { files })
    }

    pub(super) fn to_proto(&self) -> proto::PendingLfsCheckout {
        proto::PendingLfsCheckout {
            files: self
                .files
                .iter()
                .map(|(path, pointer)| proto::PendingLfsFile {
                    path: path.as_internal_file_string().to_owned(),
                    pointer: pointer.clone(),
                })
                .collect(),
        }
    }
}

enum Materialization {
    Pending,
    Obsolete,
    Restored(Metadata),
}

impl TreeState {
    /// Rechecks the selected paths, preserving pending entries outside the scope.
    /// Returns whether the derived state changed, even if no files were restored.
    pub(super) async fn refresh_pending_lfs(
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
            let paths =
                crate::lfs::state::candidates(&self.tree).map_err(|err| CheckoutError::Other {
                    message: "Failed to read LFS directory state".to_owned(),
                    err: err.into(),
                })?;
            for path in paths.into_keys().filter(|path| candidates.matches(path)) {
                let value = self.tree.path_value(&path).await?;
                let Some(TreeValue::File { id, .. }) = value.as_normal() else {
                    continue;
                };
                if !lfs.matches(&path).map_err(|err| CheckoutError::Other {
                    message: "Failed to match LFS attributes".to_owned(),
                    err: err.into(),
                })? {
                    continue;
                }
                let bytes = crate::lfs::state::small_contents(&self.store, id)
                    .map_err(|err| CheckoutError::Other {
                        message: "Failed to read an LFS pointer".to_owned(),
                        err: err.into(),
                    })?
                    .unwrap_or_default();
                if Pointer::parse(&bytes).is_some() {
                    discovered.insert(path, bytes);
                }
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
        for (path, bytes) in discovered {
            changed |= pending.files.insert(path, bytes.clone()).as_ref() != Some(&bytes);
        }
        Ok(changed)
    }

    /// Restores only known pending pointers. An initialized empty set is O(1).
    pub(super) async fn materialize_pending_lfs(
        &mut self,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let mut stats = CheckoutStats::default();
        let Some(pending) = &self.pending_lfs_checkout else {
            return Ok((stats, false));
        };
        if pending.files.is_empty() {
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
        let mut finished = Vec::new();
        let mut states = Vec::new();
        for (path, bytes) in &pending.files {
            let pointer = Pointer::parse(bytes).expect("pending pointers were validated");
            if !sparse_matcher.matches(path) || !pointer.can_materialize() {
                finished.push(path.clone());
                stats.skipped_files += 1;
                continue;
            }
            // Missing payloads cannot change the working file. Keep the pending
            // state and avoid reading it until there is something to restore.
            match cache.object_path(&pointer).symlink_metadata() {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    stats.skipped_files += 1;
                    continue;
                }
                Err(err) => {
                    return Err(CheckoutError::Other {
                        message: "Failed to inspect LFS cache".to_owned(),
                        err: err.into(),
                    });
                }
                Ok(_) => {}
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
                let Some(mut payload) = cache.open(&pointer)? else {
                    return Ok(Materialization::Pending);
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
                    state.conversion_policy = 9;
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
        }
        let changed = !finished.is_empty();
        let pending = self.pending_lfs_checkout.as_mut().unwrap();
        for path in finished {
            pending.files.remove(&path);
        }
        self.file_states.merge_in(states, &HashSet::new());
        Ok((stats, changed))
    }

    /// Explicit refreshes also discover pointers put back by external writers.
    pub(super) async fn checkout_lfs(
        &mut self,
        matcher: &dyn Matcher,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let changed = self.refresh_pending_lfs(matcher).await?;
        let (stats, materialized) = self.materialize_pending_lfs().await?;
        Ok((stats, changed || materialized))
    }
}
