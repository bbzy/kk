// Copyright 2020 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Working copy backed by files on the local filesystem.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::fs::DirEntry;
use std::fs::File;
use std::fs::Metadata;
use std::fs::OpenOptions;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::iter;
use std::mem;
use std::ops::Range;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::mpsc::Sender;
use std::sync::mpsc::channel;
use std::time::SystemTime;

use async_trait::async_trait;
use either::Either;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::io::AllowStdIo;
use itertools::EitherOrBoth;
use itertools::Itertools as _;
use jj_config::config::ConfigGetError;
use jj_config::settings::UserSettings;
use jj_core::backend::BackendError;
use jj_core::backend::CommitId;
use jj_core::backend::CopyId;
use jj_core::backend::FileId;
use jj_core::backend::MergedTreeValue;
use jj_core::backend::MergedTreeValueExt as _;
use jj_core::backend::MillisSinceEpoch;
use jj_core::backend::SymlinkId;
use jj_core::backend::TreeId;
use jj_core::backend::TreeValue;
use jj_core::commit::Commit;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::conflicts;
use jj_core::conflicts::ConflictMarkerStyle;
use jj_core::conflicts::ConflictMaterializeOptions;
use jj_core::conflicts::MIN_CONFLICT_MARKER_LEN;
use jj_core::conflicts::MaterializedTreeValue;
use jj_core::conflicts::choose_materialized_conflict_marker_len;
use jj_core::conflicts::materialize_merge_result_to_bytes;
use jj_core::conflicts::materialize_tree_value;
use jj_core::matchers::DifferenceMatcher;
use jj_core::matchers::EverythingMatcher;
use jj_core::matchers::FilesMatcher;
use jj_core::matchers::IntersectionMatcher;
use jj_core::matchers::Matcher;
use jj_core::matchers::PrefixMatcher;
use jj_core::matchers::UnionMatcher;
use jj_core::matchers::Visit;
use jj_core::matchers::VisitDirs;
use jj_core::matchers::VisitFiles;
use jj_core::merge::Merge;
use jj_core::merge::MergeBuilder;
use jj_core::merge::SameChange;
use jj_core::merged_tree::MergedTree;
use jj_core::merged_tree::TreeDiffEntry;
use jj_core::merged_tree_builder::MergedTreeBuilder;
use jj_core::object_id::ObjectId as _;
use jj_core::op_store::OperationId;
use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::repo_path::RepoPathComponent;
use jj_core::repo_path::RepoPathComponentBuf;
use jj_core::store::Store;
use jj_core::tree::Tree;
use jj_core::tree::TreeMergeExt as _;
use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::check_symlink_support;
use jj_local_util::file_util::copy_async_to_sync;
use jj_local_util::file_util::new_temp_file_with_default_permissions;
use jj_local_util::file_util::persist_temp_file;
use jj_local_util::file_util::symlink_file;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::MetadataScope;
use jj_working_copy::gitignore::GitIgnoreFile;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::CheckoutStats;
use jj_working_copy::working_copy::LockedWorkingCopy;
use jj_working_copy::working_copy::ResetError;
use jj_working_copy::working_copy::SnapshotError;
use jj_working_copy::working_copy::SnapshotOptions;
use jj_working_copy::working_copy::SnapshotProgress;
use jj_working_copy::working_copy::SnapshotStats;
use jj_working_copy::working_copy::UntrackedReason;
use jj_working_copy::working_copy::WorkingCopy;
use jj_working_copy::working_copy::WorkingCopyFactory;
use jj_working_copy::working_copy::WorkingCopyStateError;
use once_cell::unsync::OnceCell;
use pollster::FutureExt as _;
use prost::Message as _;
#[cfg(target_os = "macos")]
use rayon::iter::IntoParallelRefIterator as _;
#[cfg(not(target_os = "macos"))]
use rayon::iter::IntoParallelRefMutIterator as _;
use rayon::prelude::IndexedParallelIterator as _;
use rayon::prelude::ParallelIterator as _;
#[cfg(feature = "git")]
use tempfile::NamedTempFile;
use thiserror::Error;
use tracing::instrument;
use tracing::trace_span;

use crate::eol::CheckoutEol;
pub use crate::eol::EolConversionMode;
use crate::eol::TargetEolStrategy;
use crate::fsmonitor::FsmonitorSettings;
#[cfg(feature = "watchman")]
use crate::fsmonitor::WatchmanConfig;
#[cfg(feature = "watchman")]
use crate::fsmonitor::watchman;
use crate::repo_attributes::AttributeSource;
use crate::repo_attributes::DirectoryRules;
use crate::repo_attributes::PathAttributes;
use crate::repo_attributes::RepositoryAttributes;
use crate::repo_attributes::VerifiedWorktreeAttributes;
use jj_config::settings::HumanByteSize;

#[cfg(target_os = "macos")]
mod case_aliases;
mod clean;
mod file_state_cache;
#[cfg(feature = "git")]
mod lfs_checkout;
#[cfg(feature = "watchman")]
mod snapshot_preflight;
pub(crate) mod state_db;
pub use state_db::revision as tree_state_revision;

pub use clean::CleanError;
pub use clean::CleanOptions;
#[cfg(feature = "git")]
use lfs_checkout::PendingLfsCheckout;

/// Validates the owner tree metadata and all authoritative file-state rows.
#[cfg(feature = "git")]
pub fn validate_managed_tree_state(
    scope: &jj_local_util::metadata::MetadataScope,
) -> io::Result<()> {
    state_db::load_managed(scope).map(|_| ())
}

/// Validates either the legacy protobuf or the transactional state format.
#[cfg(feature = "git")]
pub fn validate_tree_state(path: &Path) -> io::Result<()> {
    let mut file = File::open(path)?;
    if state_db::is_database(&mut file)? {
        state_db::load(path)?;
    } else {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        crate::protos::local_working_copy::TreeState::decode(bytes.as_slice())
            .map_err(io::Error::other)?;
    }
    Ok(())
}

async fn read_gitignore(
    store: &Store,
    current_tree: &MergedTree,
    sparse_matcher: &dyn Matcher,
    disk_dir: &Path,
    repo_dir: &RepoPath,
    file_name: &RepoPathComponent,
) -> Result<Option<Vec<u8>>, SnapshotError> {
    let ignore_disk_path = disk_dir.join(file_name.as_internal_str());
    match ignore_disk_path.symlink_metadata() {
        Ok(symlink_metadata) => {
            // TODO: If the path is excluded by the sparse patterns, the potential on-disk .gitignore file
            // in that dir will never be snapshotted. Should we prefer the tree version in that case?
            // Currently we match Git, which prefers on-disk content.
            return symlink_metadata
                .is_file()
                .then(|| {
                    fs::read(&ignore_disk_path).map_err(|err| SnapshotError::Other {
                        message: format!(
                            "Failed to read ignore patterns from file {}",
                            ignore_disk_path.display()
                        ),
                        err: Box::new(err),
                    })
                })
                .transpose();
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // File doesn't exist, try to read from the repo dir.
        }
        Err(err) => {
            return Err(SnapshotError::Other {
                message: format!(
                    "Error accessing ignore patterns file {}",
                    ignore_disk_path.display()
                ),
                err: Box::new(err),
            });
        }
    }

    let ignore_fallback_repo_path = repo_dir.join(file_name);
    if sparse_matcher.matches(&ignore_fallback_repo_path) {
        // The file should have been materialized, so its absence means it was deleted from the working copy.
        return Ok(None);
    }

    let tree_values = current_tree.path_value(&ignore_fallback_repo_path).await?;
    let file_id = match tree_values.as_normal() {
        Some(TreeValue::File { id, .. }) => id,
        None | Some(TreeValue::Symlink(_) | TreeValue::GitSubmodule(_) | TreeValue::Tree(_)) => {
            return Ok(None);
        }
    };
    let mut buf = vec![];
    let mut reader = store.read_file(&ignore_fallback_repo_path, file_id).await?;
    reader
        .read_to_end(&mut buf)
        .await
        .map_err(|err| BackendError::ReadFile {
            path: ignore_fallback_repo_path,
            id: file_id.clone(),
            source: err.into(),
        })?;
    Ok(Some(buf))
}

fn symlink_target_convert_to_store(path: &Path) -> Option<Cow<'_, str>> {
    let path = path.to_str()?;
    if std::path::MAIN_SEPARATOR == '/' {
        Some(Cow::Borrowed(path))
    } else {
        // When storing the symlink target on Windows, convert "\" to "/", so that the
        // symlink remains valid on Unix.
        //
        // Note that we don't use std::path to handle the conversion, because it
        // performs poorly with Windows verbatim paths like \\?\Global\C:\file.txt.
        Some(Cow::Owned(path.replace(std::path::MAIN_SEPARATOR_STR, "/")))
    }
}

fn symlink_target_convert_to_disk(path: &str) -> PathBuf {
    let path = if std::path::MAIN_SEPARATOR == '/' {
        Cow::Borrowed(path)
    } else {
        // Use the main separator to reformat the input path to avoid creating a broken
        // symlink with the incorrect separator "/".
        //
        // See https://github.com/jj-vcs/jj/issues/6934 for the relevant bug.
        Cow::Owned(path.replace('/', std::path::MAIN_SEPARATOR_STR))
    };
    PathBuf::from(path.as_ref())
}

/// How to propagate executable bit changes in file metadata to/from the repo.
///
/// On Windows, executable bits are always ignored, but on Unix they are
/// respected by default, but may be ignored by user settings or if we find
/// that the filesystem of the working copy doesn't support executable bits.
#[derive(Clone, Copy, Debug)]
enum ExecChangePolicy {
    Ignore,
    #[cfg_attr(not(unix), expect(dead_code))]
    Respect,
}

/// The executable bit change setting as exposed to the user.
#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecChangeSetting {
    /// Ignores executable bits on disk and preserves the ones in the repo.
    Ignore,
    /// Records executable bit changes from disk and applies them on checkout.
    Respect,
    /// Respects executable bits if the filesystem supports them, otherwise
    /// ignores them.
    #[default]
    Auto,
}

impl ExecChangePolicy {
    /// Get the executable bit policy based on user settings and executable bit
    /// support in the working copy's state path.
    ///
    /// On Unix we check whether executable bits are supported in the working
    /// copy to determine respect/ignorance, but we default to respect.
    #[cfg_attr(not(unix), expect(unused_variables))]
    fn new(exec_change_setting: ExecChangeSetting, state_path: &Path) -> Self {
        #[cfg(not(unix))]
        return Self::Ignore;
        #[cfg(unix)]
        return match exec_change_setting {
            ExecChangeSetting::Ignore => Self::Ignore,
            ExecChangeSetting::Respect => Self::Respect,
            ExecChangeSetting::Auto => {
                match jj_local_util::file_util::check_executable_bit_support(state_path) {
                    Ok(false) => Self::Ignore,
                    Ok(true) => Self::Respect,
                    Err(err) => {
                        tracing::warn!(?err, "Error when checking for executable bit support");
                        Self::Respect
                    }
                }
            }
        };
    }
}

/// On-disk state of file executable as cached in the file states. This does
/// *not* necessarily equal the `executable` field of [`TreeValue::File`]: the
/// two are allowed to diverge if and only if we're ignoring executable bit
/// changes.
///
/// This will only ever be true on Windows if the repo is also being accessed
/// from a Unix version of kk, such as when accessed from WSL.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecBit(bool);

impl ExecBit {
    /// Get the executable bit for a tree value to write to the repo store.
    ///
    /// If we're ignoring the executable bit, then we fallback to the previous
    /// in-repo executable bit if present.
    fn for_tree_value(
        self,
        exec_policy: ExecChangePolicy,
        prev_in_repo: impl FnOnce() -> Option<bool>,
    ) -> bool {
        match exec_policy {
            ExecChangePolicy::Ignore => prev_in_repo().unwrap_or(false),
            ExecChangePolicy::Respect => self.0,
        }
    }

    /// Set the on-disk executable bit to be written based on the in-repo bit or
    /// the previous on-disk executable bit.
    ///
    /// On Windows, we return `false` because when we later write files, we
    /// always create them anew, and the executable bit will be `false` even if
    /// shared with a Unix machine.
    ///
    /// `prev_on_disk` is a closure because it is somewhat expensive and is only
    /// used if ignoring the executable bit on Unix.
    fn new_from_repo(
        in_repo: bool,
        exec_policy: ExecChangePolicy,
        prev_on_disk: impl FnOnce() -> Option<Self>,
    ) -> Self {
        match exec_policy {
            _ if cfg!(windows) => Self(false),
            ExecChangePolicy::Ignore => prev_on_disk().unwrap_or(Self(false)),
            ExecChangePolicy::Respect => Self(in_repo),
        }
    }

    /// Load the on-disk executable bit from file metadata.
    #[cfg_attr(not(unix), expect(unused_variables))]
    fn new_from_disk(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        return Self(metadata.permissions().mode() & 0o111 != 0);
        #[cfg(not(unix))]
        return Self(false);
    }
}

/// Read the mtime after writing, and normalize the new file's Unix mode if needed.
fn checkout_file_metadata(file: &File, exec_bit: ExecBit) -> io::Result<Metadata> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        let desired = executable_permissions(exec_bit);
        if metadata.permissions().mode() & 0o7777 != desired.mode() {
            file.set_permissions(desired)?;
        }
    }
    #[cfg(not(unix))]
    let _ = exec_bit;
    // FileState uses the mtime, which changing permissions does not update.
    Ok(metadata)
}

#[cfg(unix)]
fn executable_permissions(exec_bit: ExecBit) -> fs::Permissions {
    let mode = if exec_bit.0 { 0o755 } else { 0o644 };
    fs::Permissions::from_mode(mode)
}

/// Type of a file tracked in the working copy.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum FileType {
    /// Regular file.
    Normal {
        /// Whether the file is executable.
        exec_bit: ExecBit,
    },
    /// Symbolic link.
    Symlink,
    /// Git submodule.
    GitSubmodule,
}

/// Information about a conflict that was materialized in a file on disk.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct MaterializedConflictData {
    /// Length of the conflict markers written to the file.
    pub conflict_marker_len: u32,
}

/// Recorded state of a file in the working copy, used for detecting changes.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct FileState {
    /// Type of the file.
    pub file_type: FileType,
    /// Modification time of the file.
    pub mtime: MillisSinceEpoch,
    /// Size of the file in bytes.
    pub size: u64,
    /// Materialized conflict markers in the file, if any.
    pub materialized_conflict_data: Option<MaterializedConflictData>,
    /// Cached native conversion policy; zero means it must be re-evaluated.
    pub conversion_policy: u32,
    // TODO: What else do we need here? Git stores a lot of fields.
    // TODO: Could possibly handle case-insensitive file systems keeping an
    //       Option<PathBuf> with the actual path here.
}

impl FileState {
    const LFS_POLICY: u32 = 9;

    fn is_regular_file(&self) -> bool {
        matches!(self.file_type, FileType::Normal { .. })
            && self.materialized_conflict_data.is_none()
    }

    /// Check whether a file state appears clean compared to a previous file
    /// state, ignoring materialized conflict data.
    pub fn is_clean(&self, old_file_state: &Self) -> bool {
        self.file_type == old_file_state.file_type
            && self.mtime == old_file_state.mtime
            && self.size == old_file_state.size
            && self.conversion_policy == old_file_state.conversion_policy
    }

    /// Indicates that a file exists in the tree but that it needs to be
    /// re-stat'ed on the next snapshot.
    fn placeholder() -> Self {
        Self {
            file_type: FileType::Normal {
                exec_bit: ExecBit(false),
            },
            mtime: MillisSinceEpoch(0),
            size: 0,
            materialized_conflict_data: None,
            conversion_policy: 0,
        }
    }

    fn for_file(
        exec_bit: ExecBit,
        size: u64,
        metadata: &Metadata,
    ) -> Result<Self, MtimeOutOfRange> {
        Ok(Self {
            file_type: FileType::Normal { exec_bit },
            mtime: mtime_from_metadata(metadata)?,
            size,
            materialized_conflict_data: None,
            conversion_policy: 0,
        })
    }

    fn for_symlink(metadata: &Metadata) -> Result<Self, MtimeOutOfRange> {
        // When using fscrypt, the reported size is not the content size. So if
        // we were to record the content size here (like we do for regular files), we
        // would end up thinking the file has changed every time we snapshot.
        Ok(Self {
            file_type: FileType::Symlink,
            mtime: mtime_from_metadata(metadata)?,
            size: metadata.len(),
            materialized_conflict_data: None,
            conversion_policy: 0,
        })
    }

    fn for_gitsubmodule() -> Self {
        Self {
            file_type: FileType::GitSubmodule,
            mtime: MillisSinceEpoch(0),
            size: 0,
            materialized_conflict_data: None,
            conversion_policy: 0,
        }
    }
}

/// Owned map of paths to file states, backed by protobuf entries or a cached view.
#[derive(Clone, Debug)]
struct FileStatesMap {
    data: Vec<crate::protos::local_working_copy::FileStateEntry>,
    cached: Option<file_state_cache::CachedFileStates>,
    snapshot_validated: bool,
    dirty_rows: BTreeMap<RepoPathBuf, Option<FileState>>,
    reset_rows: bool,
    rebuilt_base: Option<file_state_cache::RebuiltBase>,
}

impl FileStatesMap {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            cached: None,
            snapshot_validated: false,
            dirty_rows: BTreeMap::new(),
            reset_rows: false,
            rebuilt_base: None,
        }
    }

    fn from_proto(
        mut data: Vec<crate::protos::local_working_copy::FileStateEntry>,
        is_sorted: bool,
    ) -> Self {
        if !is_sorted {
            data.sort_unstable_by(|entry1, entry2| {
                let path1 = RepoPath::from_internal_string(&entry1.path).unwrap();
                let path2 = RepoPath::from_internal_string(&entry2.path).unwrap();
                path1.cmp(path2)
            });
        }
        debug_assert!(is_file_state_entries_proto_unique_and_sorted(&data));
        Self {
            data,
            cached: None,
            snapshot_validated: false,
            dirty_rows: BTreeMap::new(),
            reset_rows: false,
            rebuilt_base: None,
        }
    }

    /// Merges changed and deleted entries into this map. The changed entries
    /// must be sorted by path.
    fn merge_in(
        &mut self,
        changed_file_states: Vec<(RepoPathBuf, FileState)>,
        deleted_files: &HashSet<RepoPathBuf>,
    ) {
        if changed_file_states.is_empty() && deleted_files.is_empty() {
            return;
        }
        self.snapshot_validated = false;
        self.rebuilt_base = None;
        for (path, state) in &changed_file_states {
            self.dirty_rows.insert(path.clone(), Some(state.clone()));
        }
        for path in deleted_files {
            self.dirty_rows.insert(path.clone(), None);
        }
        debug_assert!(
            changed_file_states.is_sorted_by(|(path1, _), (path2, _)| path1 < path2),
            "changed_file_states must be sorted and have no duplicates"
        );
        if deleted_files.is_empty()
            && let Some(cached) = &mut self.cached
            && file_state_cache::replace(cached, &changed_file_states).is_some()
        {
            return;
        }
        let cached = self.cached.take();
        if let Some(cached) = &cached
            && changed_file_states.is_empty()
        {
            let last_deleted = deleted_files
                .iter()
                .map(|path| path.as_internal_file_string())
                .max()
                .unwrap();
            self.data = FileStates::from_cached(cached)
                .data
                .iter()
                .filter(|entry| {
                    let path = RepoPath::from_internal_string(entry.path).unwrap();
                    // Exact matches cannot have spelling beyond the largest key.
                    entry.path > last_deleted || !deleted_files.contains(path)
                })
                .map(FileStateEntryRef::to_proto)
                .collect();
            return;
        }
        let previous = if let Some(cached) = &cached {
            Either::Left(
                FileStates::from_cached(cached)
                    .data
                    .iter()
                    .map(FileStateEntryRef::to_proto),
            )
        } else {
            Either::Right(mem::take(&mut self.data).into_iter())
        };
        self.data = itertools::merge_join_by(
            previous,
            changed_file_states,
            |old_entry, (changed_path, _)| {
                RepoPath::from_internal_string(&old_entry.path)
                    .unwrap()
                    .cmp(changed_path)
            },
        )
        .filter_map(|diff| match diff {
            EitherOrBoth::Both(_, (path, state)) | EitherOrBoth::Right((path, state)) => {
                debug_assert!(!deleted_files.contains(&path));
                Some(file_state_entry_to_proto(path, &state))
            }
            EitherOrBoth::Left(entry) => {
                let present =
                    !deleted_files.contains(RepoPath::from_internal_string(&entry.path).unwrap());
                present.then_some(entry)
            }
        })
        .collect();
    }

    fn clear(&mut self) {
        self.snapshot_validated = false;
        self.data.clear();
        self.cached = None;
        self.dirty_rows.clear();
        self.reset_rows = true;
        self.rebuilt_base = None;
    }

    /// Returns read-only map containing all file states.
    fn all(&self) -> FileStates<'_> {
        if let Some(cached) = &self.cached {
            FileStates::from_cached(cached)
        } else {
            FileStates::from_sorted(&self.data)
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum FileStateSource<'a> {
    Proto(&'a [crate::protos::local_working_copy::FileStateEntry]),
    Cached(&'a file_state_cache::CachedFileStates),
}

#[derive(Clone, Copy, Debug)]
struct FileStateEntries<'a> {
    source: FileStateSource<'a>,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
enum FileStateRef<'a> {
    Proto(Option<&'a crate::protos::local_working_copy::FileState>),
    Cached(&'a [u8]),
}

#[derive(Clone, Copy)]
struct FileStateEntryRef<'a> {
    path: &'a str,
    state: FileStateRef<'a>,
}

impl FileStateEntryRef<'_> {
    fn proto_state(&self) -> Option<crate::protos::local_working_copy::FileState> {
        match self.state {
            FileStateRef::Proto(value) => value.copied(),
            FileStateRef::Cached(row) => file_state_cache::state(row),
        }
    }

    fn file_state(&self) -> FileState {
        file_state_from_proto(&self.proto_state().unwrap())
    }

    fn to_proto(self) -> crate::protos::local_working_copy::FileStateEntry {
        crate::protos::local_working_copy::FileStateEntry {
            path: self.path.to_owned(),
            state: self.proto_state(),
        }
    }
}

impl<'a> FileStateEntries<'a> {
    fn from_proto(data: &'a [crate::protos::local_working_copy::FileStateEntry]) -> Self {
        Self {
            source: FileStateSource::Proto(data),
            start: 0,
            end: data.len(),
        }
    }

    fn from_cached(data: &'a file_state_cache::CachedFileStates) -> Self {
        Self {
            source: FileStateSource::Cached(data),
            start: 0,
            end: data.len(),
        }
    }

    fn len(&self) -> usize {
        self.end - self.start
    }

    fn is_empty(&self) -> bool {
        self.start == self.end
    }

    fn entry(&self, index: usize) -> FileStateEntryRef<'a> {
        assert!(index < self.len());
        let index = self.start + index;
        match self.source {
            FileStateSource::Proto(data) => {
                let entry = &data[index];
                FileStateEntryRef {
                    path: &entry.path,
                    state: FileStateRef::Proto(entry.state.as_ref()),
                }
            }
            FileStateSource::Cached(data) => {
                let (path, row) = data.entry(index);
                FileStateEntryRef {
                    path,
                    state: FileStateRef::Cached(row),
                }
            }
        }
    }

    fn slice(&self, range: Range<usize>) -> Self {
        assert!(range.start <= range.end && range.end <= self.len());
        Self {
            source: self.source,
            start: self.start + range.start,
            end: self.start + range.end,
        }
    }

    fn partition_point(&self, mut predicate: impl FnMut(&str) -> bool) -> usize {
        match self.source {
            FileStateSource::Proto(data) => {
                data[self.start..self.end].partition_point(|entry| predicate(&entry.path))
            }
            FileStateSource::Cached(data) => data
                .rows(self.start..self.end)
                .partition_point(|row| predicate(data.entry_from_row(row).0)),
        }
    }

    fn binary_search_by(&self, mut compare: impl FnMut(&str) -> Ordering) -> Result<usize, usize> {
        match self.source {
            FileStateSource::Proto(data) => {
                data[self.start..self.end].binary_search_by(|entry| compare(&entry.path))
            }
            FileStateSource::Cached(data) => data
                .rows(self.start..self.end)
                .binary_search_by(|row| compare(data.entry_from_row(row).0)),
        }
    }

    fn iter(&self) -> FileStateEntriesIter<'a> {
        FileStateEntriesIter {
            entries: *self,
            range: 0..self.len(),
        }
    }
}

#[derive(Clone, Debug)]
struct FileStateEntriesIter<'a> {
    entries: FileStateEntries<'a>,
    range: Range<usize>,
}

impl<'a> Iterator for FileStateEntriesIter<'a> {
    type Item = FileStateEntryRef<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        self.range.next().map(|index| self.entries.entry(index))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        self.range.nth(n).map(|index| self.entries.entry(index))
    }
}

impl DoubleEndedIterator for FileStateEntriesIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.range
            .next_back()
            .map(|index| self.entries.entry(index))
    }

    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        self.range
            .nth_back(n)
            .map(|index| self.entries.entry(index))
    }
}

impl ExactSizeIterator for FileStateEntriesIter<'_> {}
impl iter::FusedIterator for FileStateEntriesIter<'_> {}

/// Iterates cached file states, decoding only entries that are requested.
#[derive(Clone, Debug)]
pub struct FileStatesIter<'a> {
    entries: FileStateEntriesIter<'a>,
}

impl<'a> Iterator for FileStatesIter<'a> {
    type Item = (&'a RepoPath, FileState);
    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next().map(file_state_entry_from_view)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.entries.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        self.entries.nth(n).map(file_state_entry_from_view)
    }
}

impl DoubleEndedIterator for FileStatesIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.entries.next_back().map(file_state_entry_from_view)
    }

    fn nth_back(&mut self, n: usize) -> Option<Self::Item> {
        self.entries.nth_back(n).map(file_state_entry_from_view)
    }
}

impl ExactSizeIterator for FileStatesIter<'_> {}
impl iter::FusedIterator for FileStatesIter<'_> {}

/// Read-only map of path to file states, possibly filtered by path prefix.
#[derive(Clone, Copy, Debug)]
pub struct FileStates<'a> {
    data: FileStateEntries<'a>,
}

impl<'a> FileStates<'a> {
    fn from_sorted(data: &'a [crate::protos::local_working_copy::FileStateEntry]) -> Self {
        debug_assert!(is_file_state_entries_proto_unique_and_sorted(data));
        Self {
            data: FileStateEntries::from_proto(data),
        }
    }

    fn from_cached(cached: &'a file_state_cache::CachedFileStates) -> Self {
        Self {
            data: FileStateEntries::from_cached(cached),
        }
    }

    #[cfg(test)]
    fn entries_to_proto(&self) -> Vec<crate::protos::local_working_copy::FileStateEntry> {
        self.data.iter().map(|entry| entry.to_proto()).collect()
    }

    /// Returns file states under the given directory path.
    pub fn prefixed(&self, base: &RepoPath) -> Self {
        let range = self.prefixed_range(base);
        Self {
            data: self.data.slice(range),
        }
    }

    /// Faster version of `prefixed("<dir>/<base>")`. Requires that all entries
    /// share the same prefix `dir`.
    fn prefixed_at(&self, dir: &RepoPath, base: &RepoPathComponent) -> Self {
        let range = self.prefixed_range_at(dir, base);
        Self {
            data: self.data.slice(range),
        }
    }

    /// Returns true if this contains no entries.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Returns true if the given `path` exists.
    pub fn contains_path(&self, path: &RepoPath) -> bool {
        self.exact_position(path).is_some()
    }

    /// Returns file state for the given `path`.
    pub fn get(&self, path: &RepoPath) -> Option<FileState> {
        let pos = self.exact_position(path)?;
        Some(self.data.entry(pos).file_state())
    }

    /// Returns the executable bit state if `path` is a normal file.
    pub fn get_exec_bit(&self, path: &RepoPath) -> Option<ExecBit> {
        match self.get(path)?.file_type {
            FileType::Normal { exec_bit } => Some(exec_bit),
            FileType::Symlink | FileType::GitSubmodule => None,
        }
    }

    /// Faster version of `get("<dir>/<name>")`. Requires that all entries share
    /// the same prefix `dir`.
    fn get_at(&self, dir: &RepoPath, name: &RepoPathComponent) -> Option<FileState> {
        let pos = self.exact_position_at(dir, name)?;
        Some(self.data.entry(pos).file_state())
    }

    fn exact_position(&self, path: &RepoPath) -> Option<usize> {
        self.data
            .binary_search_by(|entry| RepoPath::from_internal_string(entry).unwrap().cmp(path))
            .ok()
    }

    fn exact_position_at(&self, dir: &RepoPath, name: &RepoPathComponent) -> Option<usize> {
        debug_assert!(self.paths().all(|path| path.starts_with(dir)));
        let slash_len = usize::from(!dir.is_root());
        let prefix_len = dir.as_internal_file_string().len() + slash_len;
        self.data
            .binary_search_by(|entry| {
                let tail = entry.get(prefix_len..).unwrap_or("");
                match tail.split_once('/') {
                    // "<name>/*" > "<name>"
                    Some((pre, _)) => pre.cmp(name.as_internal_str()).then(Ordering::Greater),
                    None => tail.cmp(name.as_internal_str()),
                }
            })
            .ok()
    }

    fn prefixed_range(&self, base: &RepoPath) -> Range<usize> {
        let start = self
            .data
            .partition_point(|entry| RepoPath::from_internal_string(entry).unwrap() < base);
        let len = self
            .data
            .slice(start..self.data.len())
            .partition_point(|entry| {
                RepoPath::from_internal_string(entry)
                    .unwrap()
                    .starts_with(base)
            });
        start..(start + len)
    }

    fn prefixed_range_at(&self, dir: &RepoPath, base: &RepoPathComponent) -> Range<usize> {
        debug_assert!(self.paths().all(|path| path.starts_with(dir)));
        let slash_len = usize::from(!dir.is_root());
        let prefix_len = dir.as_internal_file_string().len() + slash_len;
        let start = self.data.partition_point(|entry| {
            let tail = entry.get(prefix_len..).unwrap_or("");
            let entry_name = tail.split_once('/').map_or(tail, |(name, _)| name);
            entry_name < base.as_internal_str()
        });
        let len = self
            .data
            .slice(start..self.data.len())
            .partition_point(|entry| {
                let tail = entry.get(prefix_len..).unwrap_or("");
                let entry_name = tail.split_once('/').map_or(tail, |(name, _)| name);
                entry_name == base.as_internal_str()
            });
        start..(start + len)
    }

    /// Iterates file state entries sorted by path.
    pub fn iter(&self) -> FileStatesIter<'a> {
        FileStatesIter {
            entries: self.data.iter(),
        }
    }

    /// Iterates sorted file paths.
    pub fn paths(&self) -> impl ExactSizeIterator<Item = &'a RepoPath> + use<'a> {
        self.data
            .iter()
            .map(|entry| RepoPath::from_internal_string(entry.path).unwrap())
    }
}

impl<'a> IntoIterator for FileStates<'a> {
    type Item = (&'a RepoPath, FileState);
    type IntoIter = FileStatesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

fn file_state_from_proto(proto: &crate::protos::local_working_copy::FileState) -> FileState {
    let file_type = match proto.file_type() {
        crate::protos::local_working_copy::FileType::Normal => FileType::Normal {
            exec_bit: ExecBit(false),
        },
        // On Windows, `FileType::Executable` can exist if the repo is being
        // shared with a Unix version of kk, such as when accessed from WSL.
        crate::protos::local_working_copy::FileType::Executable => FileType::Normal {
            exec_bit: ExecBit(true),
        },
        crate::protos::local_working_copy::FileType::Symlink => FileType::Symlink,
        #[expect(deprecated)]
        crate::protos::local_working_copy::FileType::Conflict => FileType::Normal {
            exec_bit: ExecBit(false),
        },
        crate::protos::local_working_copy::FileType::GitSubmodule => FileType::GitSubmodule,
    };
    FileState {
        file_type,
        mtime: MillisSinceEpoch(proto.mtime_millis_since_epoch),
        size: proto.size,
        conversion_policy: proto.conversion_policy,
        materialized_conflict_data: proto.materialized_conflict_data.as_ref().map(|data| {
            MaterializedConflictData {
                conflict_marker_len: data.conflict_marker_len,
            }
        }),
    }
}

fn file_state_to_proto(file_state: &FileState) -> crate::protos::local_working_copy::FileState {
    let mut proto = crate::protos::local_working_copy::FileState::default();
    let file_type = match &file_state.file_type {
        FileType::Normal { exec_bit } => {
            if exec_bit.0 {
                crate::protos::local_working_copy::FileType::Executable
            } else {
                crate::protos::local_working_copy::FileType::Normal
            }
        }
        FileType::Symlink => crate::protos::local_working_copy::FileType::Symlink,
        FileType::GitSubmodule => crate::protos::local_working_copy::FileType::GitSubmodule,
    };
    proto.file_type = file_type as i32;
    proto.mtime_millis_since_epoch = file_state.mtime.0;
    proto.size = file_state.size;
    proto.conversion_policy = file_state.conversion_policy;
    proto.materialized_conflict_data = file_state.materialized_conflict_data.map(|data| {
        crate::protos::local_working_copy::MaterializedConflictData {
            conflict_marker_len: data.conflict_marker_len,
        }
    });
    proto
}

fn file_state_entry_from_view(entry: FileStateEntryRef<'_>) -> (&RepoPath, FileState) {
    (
        RepoPath::from_internal_string(entry.path).unwrap(),
        entry.file_state(),
    )
}

fn file_state_entry_to_proto(
    path: RepoPathBuf,
    state: &FileState,
) -> crate::protos::local_working_copy::FileStateEntry {
    crate::protos::local_working_copy::FileStateEntry {
        path: path.into_internal_string(),
        state: Some(file_state_to_proto(state)),
    }
}

fn is_file_state_entries_proto_unique_and_sorted(
    data: &[crate::protos::local_working_copy::FileStateEntry],
) -> bool {
    data.iter()
        .map(|entry| RepoPath::from_internal_string(&entry.path).unwrap())
        .is_sorted_by(|path1, path2| path1 < path2)
}

fn sparse_patterns_from_proto(
    proto: Option<&crate::protos::local_working_copy::SparsePatterns>,
) -> Vec<RepoPathBuf> {
    let mut sparse_patterns = vec![];
    if let Some(proto_sparse_patterns) = proto {
        for prefix in &proto_sparse_patterns.prefixes {
            sparse_patterns.push(RepoPathBuf::from_internal_string(prefix).unwrap());
        }
    } else {
        // For compatibility with old working copies.
        // TODO: Delete this is late 2022 or so.
        sparse_patterns.push(RepoPathBuf::root());
    }
    sparse_patterns
}

#[cfg(feature = "git")]
const MIN_PARALLEL_CHECKOUT_FILES: usize = 4096;

// Only remove empty directories made by this checkout, including on fallback
// when two different tree names resolve to the same directory.
#[cfg(all(unix, feature = "git"))]
#[derive(Default)]
struct CheckoutDirectories(Vec<(PathBuf, [u8; 16])>);

#[cfg(all(unix, feature = "git"))]
impl Drop for CheckoutDirectories {
    fn drop(&mut self) {
        for (path, id) in &self.0 {
            if FileIdentity::from_symlink_path(path)
                .and_then(|current| current.persistent_id())
                .is_ok_and(|current| current == *id)
            {
                let _ = fs::remove_dir(path);
            }
        }
    }
}

struct CheckoutChanges {
    blocked_additions: Vec<RepoPathBuf>,
    stats: CheckoutStats,
    preserves_coverage: bool,
    changed: Vec<(RepoPathBuf, FileState)>,
    deleted: HashSet<RepoPathBuf>,
}

/// Defers empty-parent removal while adjacent entries use the same directory.
/// Dropping this guard also completes cleanup on a failed checkout.
#[derive(Default)]
struct DirectoryCleanup {
    pending: Option<(RepoPathBuf, PathBuf)>,
}

impl DirectoryCleanup {
    fn finish_before(&mut self, parent: &RepoPath) -> bool {
        let Some((previous, _)) = &self.pending else {
            return false;
        };
        if previous.as_ref() == parent {
            return false;
        }

        self.finish();
        true
    }

    fn defer(&mut self, parent: &RepoPath, disk_parent: &Path) {
        if let Some((previous, _)) = &self.pending {
            debug_assert_eq!(previous.as_ref(), parent);
            return;
        }

        self.pending = Some((parent.to_owned(), disk_parent.to_owned()));
    }

    fn finish(&mut self) {
        let Some((_, disk_parent)) = self.pending.take() else {
            return;
        };
        let mut parent_dir = disk_parent.as_path();
        loop {
            if fs::remove_dir(parent_dir).is_err() {
                break;
            }

            parent_dir = parent_dir.parent().unwrap();
        }
    }
}

impl Drop for DirectoryCleanup {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Creates intermediate directories from the `working_copy_path` to the
/// `repo_path` parent. Returns disk path for the `repo_path` file.
///
/// If an intermediate directory exists and if it is a file or symlink, this
/// function returns `Ok(None)` to signal that the path should be skipped.
/// The `working_copy_path` directory may be a symlink.
///
/// If an existing or newly-created sub directory points to ".git", ".kk", or ".jj",
/// this function returns an error.
///
/// Note that this does not prevent TOCTOU bugs caused by concurrent checkouts.
/// Another process may remove the directory created by this function and put a
/// symlink there.
fn create_parent_dirs(
    working_copy_path: &Path,
    repo_path: &RepoPath,
) -> Result<Option<PathBuf>, CheckoutError> {
    let (parent_path, basename) = repo_path.split().expect("repo path shouldn't be root");
    let mut dir_path = working_copy_path.to_owned();
    for c in parent_path.components() {
        // Ensure that the name is a normal entry of the current dir_path.
        dir_path.push(c.to_fs_name().map_err(|err| err.with_path(repo_path))?);
        // A directory named ".git", ".kk", or ".jj" can be temporarily created. It
        // might trick workspace path discovery, but is harmless so long as the
        // directory is empty.
        let (new_dir_created, is_dir) = match fs::create_dir(&dir_path) {
            Ok(()) => (true, true), // New directory
            Err(err) => match dir_path.symlink_metadata() {
                Ok(m) => (false, m.is_dir()), // Existing file or directory
                Err(_) => {
                    return Err(CheckoutError::Other {
                        message: format!(
                            "Failed to create parent directories for {}",
                            repo_path.to_fs_path_unchecked(working_copy_path).display(),
                        ),
                        err: err.into(),
                    });
                }
            },
        };
        // Invalid component (e.g. "..") should have been rejected.
        // The current dir_path should be an entry of dir_path.parent().
        reject_reserved_existing_path(&dir_path).inspect_err(|_| {
            if new_dir_created {
                fs::remove_dir(&dir_path).ok();
            }
        })?;
        if !is_dir {
            return Ok(None); // Skip existing file or symlink
        }
    }

    let mut file_path = dir_path;
    file_path.push(
        basename
            .to_fs_name()
            .map_err(|err| err.with_path(repo_path))?,
    );
    Ok(Some(file_path))
}

/// Removes existing file named `disk_path` if any. Returns `Ok(true)` if the
/// file was there and got removed, meaning that new file can be safely created.
///
/// If the existing file points to ".git", ".kk", or ".jj", this function returns an
/// error.
fn remove_old_file(disk_path: &Path) -> Result<bool, CheckoutError> {
    reject_reserved_existing_path(disk_path)?;
    match fs::remove_file(disk_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        // Not checking io::ErrorKind::IsADirectory because unlink() of a
        // directory fails with EPERM on macOS (as allowed by POSIX.)
        Err(_) if disk_path.symlink_metadata().is_ok_and(|m| m.is_dir()) => Ok(false),
        Err(err) => Err(CheckoutError::Other {
            message: format!("Failed to remove file {}", disk_path.display()),
            err: err.into(),
        }),
    }
}

/// Removes existing submodule directory named `disk_path` if any. Returns
/// `Ok(true)` if the directory was there and got removed, meaning that new file
/// can be safely created.
///
/// The directory will not be removed if it is not empty, as it could contain
/// untracked or modified files. This is in line with Git's behavior.
fn remove_old_submodule_dir(disk_path: &Path) -> Result<bool, CheckoutError> {
    match fs::remove_dir(disk_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(err) => Err(CheckoutError::Other {
            message: format!(
                "Failed to remove submodule directory {}",
                disk_path.display()
            ),
            err: err.into(),
        }),
    }
}

/// A checked new file, removed if preparation fails before writing starts.
struct CreatedFile<'a> {
    disk_path: &'a Path,
    opened: Option<(File, FileIdentity)>,
}

impl CreatedFile<'_> {
    fn into_file(mut self) -> File {
        let (file, _) = self.opened.take().expect("created file already consumed");
        file
    }

    fn remove(mut self) -> Result<(), CheckoutError> {
        drop(self.opened.take());
        fs::remove_file(self.disk_path).map_err(|err| CheckoutError::Other {
            message: format!(
                "Failed to remove temporary file {}",
                self.disk_path.display()
            ),
            err: err.into(),
        })
    }
}

impl Drop for CreatedFile<'_> {
    fn drop(&mut self) {
        if let Some((file, identity)) = self.opened.take() {
            // Preparation may await EOL conversion. Preserve an untracked file
            // that replaced our empty file during that wait.
            let owned = FileIdentity::from_symlink_path(self.disk_path)
                .is_ok_and(|current| current == identity);
            drop((file, identity));
            if owned {
                fs::remove_file(self.disk_path).ok();
            }
        }
    }
}

/// Creates and validates a file without overwriting existing paths or following
/// symlinks. Existing paths are checked for reserved aliases and return `None`.
fn prepare_new_file(disk_path: &Path) -> Result<Option<CreatedFile<'_>>, CheckoutError> {
    let new_file = match OpenOptions::new()
        .write(true)
        .create_new(true) // Don't overwrite, don't follow symlink
        .open(disk_path)
    {
        Ok(file) => Some(file),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => None,
        // Workaround for "Access is denied. (os error 5)" error on Windows.
        Err(_) => match disk_path.symlink_metadata() {
            Ok(_) => None,
            Err(err) => {
                return Err(CheckoutError::Other {
                    message: format!("Failed to stat {}", disk_path.display()),
                    err: err.into(),
                });
            }
        },
    };

    if let Some(new_file) = new_file {
        let identity = match reject_reserved_existing_file(&new_file, disk_path) {
            Ok(identity) => identity,
            Err(err) => {
                drop(new_file);
                fs::remove_file(disk_path).ok();
                return Err(err);
            }
        };
        Ok(Some(CreatedFile {
            disk_path,
            opened: Some((new_file, identity)),
        }))
    } else {
        reject_reserved_existing_path(disk_path)?;
        Ok(None)
    }
}

fn open_checkout_file(
    disk_path: &Path,
    created: Option<CreatedFile<'_>>,
) -> Result<File, CheckoutError> {
    if let Some(created) = created {
        debug_assert_eq!(created.disk_path, disk_path);
        return Ok(created.into_file());
    }
    OpenOptions::new()
        .write(true)
        .create_new(true) // Don't overwrite un-ignored files or follow symlinks.
        .open(disk_path)
        .map_err(|err| CheckoutError::Other {
            message: format!("Failed to open file {} for writing", disk_path.display()),
            err: err.into(),
        })
}

const RESERVED_DIR_NAMES: &[&str] = &[".git", ".kk", ".jj"];

fn has_nested_repository(directory: &Path) -> bool {
    RESERVED_DIR_NAMES
        .iter()
        .any(|name| directory.join(name).symlink_metadata().is_ok())
}

fn file_identity_from_symlink_path(disk_path: &Path) -> io::Result<Option<FileIdentity>> {
    match FileIdentity::from_symlink_path(disk_path) {
        Ok(identity) => Ok(Some(identity)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Wrapper for [`reject_reserved_existing_file_identity`] which avoids a
/// syscall by converting the provided `file` to a `FileIdentity` via its
/// file descriptor.
///
/// See [`reject_reserved_existing_file_identity`] for more info.
fn reject_reserved_existing_file(
    file: &File,
    disk_path: &Path,
) -> Result<FileIdentity, CheckoutError> {
    // Note: since the file is open, we don't expect that it's possible for
    // `io::ErrorKind::NotFound` to be a possible error returned here.
    let file_identity = FileIdentity::from_file_ref(file).map_err(|err| CheckoutError::Other {
        message: format!("Failed to validate path {}", disk_path.display()),
        err: err.into(),
    })?;

    reject_reserved_existing_file_identity(&file_identity, disk_path)?;
    Ok(file_identity)
}

/// Wrapper for [`reject_reserved_existing_file_identity`] which converts
/// the provided `disk_path` to a `FileIdentity`.
///
/// See [`reject_reserved_existing_file_identity`] for more info.
///
/// # Remarks
///
/// On Windows, this incurs an additional syscall cost to open and close the
/// file `HANDLE` for `disk_path`. On Unix, `lstat()` is used.
fn reject_reserved_existing_path(disk_path: &Path) -> Result<(), CheckoutError> {
    let Some(disk_identity) =
        file_identity_from_symlink_path(disk_path).map_err(|err| CheckoutError::Other {
            message: format!("Failed to validate path {}", disk_path.display()),
            err: err.into(),
        })?
    else {
        // If the existing disk_path pointed to the reserved path, we would have
        // gotten an identity back. Since we got nothing, the file does not exist
        // and cannot be a reserved path name.
        return Ok(());
    };

    reject_reserved_existing_file_identity(&disk_identity, disk_path)
}

/// Suppose the `disk_path` exists, checks if the last component points to
/// ".git", ".kk", or ".jj" in the same parent directory.
///
/// `disk_identity` is expected to be an identity of the file described by
/// `disk_path`.
///
/// # Remarks
///
/// On Windows, this incurs a syscall cost to open and close a file `HANDLE` for
/// each filename in `RESERVED_DIR_NAMES`. On Unix, `lstat()` is used.
fn reject_reserved_existing_file_identity(
    disk_identity: &FileIdentity,
    disk_path: &Path,
) -> Result<(), CheckoutError> {
    let parent_dir_path = disk_path.parent().expect("content path shouldn't be root");
    for name in RESERVED_DIR_NAMES {
        let reserved_path = parent_dir_path.join(name);

        let Some(reserved_identity) =
            file_identity_from_symlink_path(&reserved_path).map_err(|err| {
                CheckoutError::Other {
                    message: format!("Failed to validate path {}", disk_path.display()),
                    err: err.into(),
                }
            })?
        else {
            // If the existing disk_path pointed to the reserved path, we would have
            // gotten an identity back. Since we got nothing, the file does not exist
            // and cannot be a reserved path name.
            continue;
        };

        if disk_identity == &reserved_identity {
            return Err(CheckoutError::ReservedPathComponent {
                path: disk_path.to_owned(),
                name,
            });
        }
    }

    Ok(())
}

#[derive(Debug, Error)]
#[error("Out-of-range file modification time")]
struct MtimeOutOfRange;

fn mtime_from_metadata(metadata: &Metadata) -> Result<MillisSinceEpoch, MtimeOutOfRange> {
    let time = metadata
        .modified()
        .expect("File mtime not supported on this platform?");
    system_time_to_millis(time).ok_or(MtimeOutOfRange)
}

fn system_time_to_millis(time: SystemTime) -> Option<MillisSinceEpoch> {
    let millis = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).ok()?,
        Err(err) => -i64::try_from(err.duration().as_millis()).ok()?,
    };
    Some(MillisSinceEpoch(millis))
}

/// Create a new [`FileState`] from metadata.
fn file_state(metadata: &Metadata) -> Result<Option<FileState>, MtimeOutOfRange> {
    let metadata_file_type = metadata.file_type();
    let file_type = if metadata_file_type.is_dir() {
        None
    } else if metadata_file_type.is_symlink() {
        Some(FileType::Symlink)
    } else if metadata_file_type.is_file() {
        let exec_bit = ExecBit::new_from_disk(metadata);
        Some(FileType::Normal { exec_bit })
    } else {
        None
    };
    if let Some(file_type) = file_type {
        Ok(Some(FileState {
            file_type,
            mtime: mtime_from_metadata(metadata)?,
            size: metadata.len(),
            materialized_conflict_data: None,
            conversion_policy: 0,
        }))
    } else {
        Ok(None)
    }
}

fn entry_metadata(entry: &DirEntry) -> Result<Metadata, SnapshotError> {
    entry.metadata().map_err(|err| SnapshotError::Other {
        message: format!("Failed to stat file {}", entry.path().display()),
        err: err.into(),
    })
}

struct VerifiedAttributeMatcher {
    matcher: Box<dyn Matcher>,
    files: Arc<VerifiedWorktreeAttributes>,
}

struct FsmonitorMatcher {
    matcher: Option<Box<dyn Matcher>>,
    #[cfg(feature = "git")]
    exact_path_count: Option<usize>,
    #[cfg(feature = "git")]
    // Some only when every notified leaf is a tracked regular file.
    // Empty means none of those files was stored with LFS.
    tracked_lfs: Option<BTreeSet<RepoPathBuf>>,
    verified_attributes: Option<VerifiedAttributeMatcher>,
    attribute_paths: HashSet<RepoPathBuf>,
    watchman_clock: Option<crate::protos::local_working_copy::WatchmanClock>,
    should_update_watchman_clock: bool,
}

/// Settings specific to the tree state of the [`LocalWorkingCopy`] backend.
#[derive(Clone, Debug)]
pub struct TreeStateSettings {
    /// Conflict marker style to use when materializing files or when checking
    /// changed files.
    pub conflict_marker_style: ConflictMarkerStyle,
    /// Configuring auto-converting CRLF line endings into LF when you add a
    /// file to the backend, and vice versa when it checks out code onto your
    /// filesystem.
    pub eol_conversion_mode: EolConversionMode,
    /// Default checkout endings for attribute-based conversion.
    pub checkout_eol: CheckoutEol,
    /// Configured new-file limit, if available, for initializing conversion state
    /// during the first checkout. Zero in the configuration means no limit.
    pub max_new_file_size: Option<u64>,
    /// Whether to ignore changes to the executable bit for files on Unix.
    pub exec_change_setting: ExecChangeSetting,
    /// The fsmonitor (e.g. Watchman) to use, if any.
    pub fsmonitor_settings: FsmonitorSettings,
}

impl TreeStateSettings {
    /// Create [`TreeStateSettings`] from [`UserSettings`].
    pub fn try_from_user_settings(user_settings: &UserSettings) -> Result<Self, ConfigGetError> {
        // This optional input only seeds checkout's cache. Snapshot options
        // validate the setting when a snapshot is actually requested.
        let max_new_file_size: Option<HumanByteSize> = user_settings
            .get_value_with("snapshot.max-new-file-size", TryInto::try_into)
            .ok();
        Ok(Self {
            conflict_marker_style: user_settings.get("ui.conflict-marker-style")?,
            eol_conversion_mode: EolConversionMode::try_from_settings(user_settings)?,
            checkout_eol: user_settings.get("working-copy.checkout-eol")?,
            max_new_file_size: max_new_file_size
                .map(|HumanByteSize(size)| if size == 0 { u64::MAX } else { size }),
            exec_change_setting: user_settings.get("working-copy.exec-bit-change")?,
            fsmonitor_settings: FsmonitorSettings::from_settings(user_settings)?,
        })
    }
}

/// State of the files in a working copy, stored in the `tree_state` file.
pub struct TreeState {
    store: Arc<Store>,
    working_copy_path: PathBuf,
    state_path: PathBuf,
    tree: MergedTree,
    file_states: FileStatesMap,
    // Currently only path prefixes
    sparse_patterns: Vec<RepoPathBuf>,
    own_mtime: MillisSinceEpoch,
    owner_metadata: Option<MetadataScope>,
    next_snapshot_mtime: Option<MillisSinceEpoch>,
    snapshot_boundary_needed: AtomicBool,
    symlink_support: bool,

    /// The most recent clock value returned by Watchman. Will only be set if
    /// the repo is configured to use the Watchman filesystem monitor and
    /// Watchman has been queried at least once.
    watchman_clock: Option<crate::protos::local_working_copy::WatchmanClock>,
    #[cfg(feature = "watchman")]
    prepared_watchman_query: Arc<std::sync::Mutex<Option<PreparedWatchmanQuery>>>,

    conflict_marker_style: ConflictMarkerStyle,
    exec_policy: OnceLock<ExecChangePolicy>,
    exec_change_setting: ExecChangeSetting,
    fsmonitor_settings: FsmonitorSettings,
    target_eol_strategy: TargetEolStrategy,
    configured_max_new_file_size: Option<u64>,
    conversion_fingerprint: Option<u64>,
    #[cfg(feature = "watchman")]
    snapshot_proof: Option<snapshot_preflight::SnapshotProof>,
    #[cfg(feature = "git")]
    pending_lfs_checkout: Option<PendingLfsCheckout>,
}

/// Error when reading or writing the [`TreeState`].
#[derive(Debug, Error)]
pub enum TreeStateError {
    /// Failed to read the `tree_state` file.
    #[error("Reading tree state from {path:?}")]
    ReadTreeState {
        /// Path to the `tree_state` file.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Failed to decode the `tree_state` file.
    #[error("Decoding tree state from {path:?}")]
    DecodeTreeState {
        /// Path to the `tree_state` file.
        path: PathBuf,
        /// Underlying decoding error.
        source: prost::DecodeError,
    },
    /// Failed to write the tree state to a temporary file.
    #[error("Writing tree state to temporary file {path:?}")]
    WriteTreeState {
        /// Path to the state directory.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Failed to move the temporary file to the `tree_state` file.
    #[error("Persisting tree state to file {path:?}")]
    PersistTreeState {
        /// Path to the `tree_state` file.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Error from the filesystem monitor.
    #[error("Filesystem monitor error")]
    Fsmonitor(#[source] Box<dyn Error + Send + Sync>),
}

impl TreeState {
    fn cache_scope(&self) -> Vec<u8> {
        match &self.owner_metadata {
            Some(scope) => [scope.module_id(), scope.workspace_id()].concat(),
            None => self.state_path.as_os_str().as_encoded_bytes().to_vec(),
        }
    }

    /// Returns the root directory of the working copy.
    pub fn working_copy_path(&self) -> &Path {
        &self.working_copy_path
    }

    /// Returns the tree that the working copy was last checked out at or
    /// snapshotted to.
    pub fn current_tree(&self) -> &MergedTree {
        &self.tree
    }

    /// Returns the recorded states of all tracked files.
    pub fn file_states(&self) -> FileStates<'_> {
        self.file_states.all()
    }

    /// Returns the sparse patterns (path prefixes) of the working copy.
    pub fn sparse_patterns(&self) -> &Vec<RepoPathBuf> {
        &self.sparse_patterns
    }

    fn sparse_matcher(&self) -> Box<dyn Matcher> {
        Box::new(PrefixMatcher::new(&self.sparse_patterns))
    }

    /// Creates an empty tree state and saves it in `state_path`.
    pub fn init(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        tree_state_settings: &TreeStateSettings,
    ) -> Result<Self, TreeStateError> {
        let mut wc = Self::empty(store, working_copy_path, state_path, tree_state_settings);
        wc.save()?;
        Ok(wc)
    }

    /// Like `init` but does not persist the initial empty tree state to
    /// disk. Use when the caller will save state itself only after a
    /// successful operation (e.g. to use `tree_state` file absence as a
    /// dirty marker).
    pub fn init_without_saving(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        tree_state_settings: &TreeStateSettings,
    ) -> Self {
        Self::empty(store, working_copy_path, state_path, tree_state_settings)
    }

    fn empty(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        TreeStateSettings {
            conflict_marker_style,
            eol_conversion_mode,
            checkout_eol,
            max_new_file_size,
            exec_change_setting,
            fsmonitor_settings,
        }: &TreeStateSettings,
    ) -> Self {
        let target_eol_strategy = TargetEolStrategy::new(*eol_conversion_mode, *checkout_eol);
        Self {
            store: store.clone(),
            working_copy_path,
            state_path,
            tree: store.empty_merged_tree(),
            file_states: FileStatesMap::new(),
            sparse_patterns: vec![RepoPathBuf::root()],
            own_mtime: MillisSinceEpoch(0),
            owner_metadata: None,
            next_snapshot_mtime: None,
            snapshot_boundary_needed: AtomicBool::new(false),
            symlink_support: check_symlink_support().unwrap_or(false),
            watchman_clock: None,
            #[cfg(feature = "watchman")]
            prepared_watchman_query: Arc::default(),
            conflict_marker_style: *conflict_marker_style,
            exec_policy: OnceLock::new(),
            exec_change_setting: *exec_change_setting,
            fsmonitor_settings: fsmonitor_settings.clone(),
            target_eol_strategy,
            configured_max_new_file_size: *max_new_file_size,
            conversion_fingerprint: None,
            #[cfg(feature = "watchman")]
            snapshot_proof: None,
            #[cfg(feature = "git")]
            pending_lfs_checkout: Some(PendingLfsCheckout::default()),
        }
    }

    /// Loads the tree state from `state_path`, initializing a new one if it
    /// doesn't exist.
    pub fn load(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        tree_state_settings: &TreeStateSettings,
    ) -> Result<Self, TreeStateError> {
        let tree_state_path = state_path.join("tree_state");
        let file = match File::open(&tree_state_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Self::init(store, working_copy_path, state_path, tree_state_settings);
            }
            Err(err) => {
                return Err(TreeStateError::ReadTreeState {
                    path: tree_state_path,
                    source: err,
                });
            }
            Ok(file) => file,
        };

        let mut wc = Self::empty(store, working_copy_path, state_path, tree_state_settings);
        wc.read(&tree_state_path, file)?;
        Ok(wc)
    }

    /// Stages a legacy tree state without touching worktree files or publishing.
    /// The caller must hold its working-copy lock and abort the owner on failure.
    pub fn stage_legacy(state_path: &Path, scope: &MetadataScope) -> io::Result<()> {
        state_db::stage_legacy(state_path, scope)
    }

    /// Initializes tree state in the owner's preparation phase, without a child database.
    pub fn init_managed(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        settings: &TreeStateSettings,
        scope: MetadataScope,
    ) -> Result<Self, TreeStateError> {
        let mut state = Self::empty(store, working_copy_path, state_path, settings);
        state.owner_metadata = Some(scope);
        state.save()?;
        Ok(state)
    }

    /// Loads tree metadata and file rows from the main repository's database.
    pub fn load_managed(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        settings: &TreeStateSettings,
        scope: MetadataScope,
    ) -> Result<Self, TreeStateError> {
        let source = state_db::managed_source(&scope);
        let cached = source.and_then(|source| file_state_cache::load(&state_path, source));
        let (proto, files) = if let Some(cached) = cached {
            cached
        } else {
            let (mut metadata, mut files) =
                state_db::load_managed(&scope).map_err(|source| TreeStateError::ReadTreeState {
                    path: state_path.clone(),
                    source,
                })?;
            if let Some(source) = source {
                let entries = files.all().data;
                if metadata.pending_lfs_checkout.is_none() {
                    files.rebuilt_base = file_state_cache::rebuild_without_pending(
                        &state_path,
                        &mut metadata,
                        entries,
                        source,
                    );
                } else {
                    file_state_cache::save(&state_path, &mut metadata, entries, source, false, false);
                }
            }
            (metadata, files)
        };
        let mut state = Self::empty(store, working_copy_path, state_path, settings);
        state.owner_metadata = Some(scope);
        state.update_own_mtime();
        state.apply_state(proto, files);
        Ok(state)
    }

    fn update_own_mtime(&mut self) {
        if let Some(scope) = &self.owner_metadata {
            let stored = scope
                .record("snapshot-mtime", b"")
                .ok()
                .flatten()
                .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
                .map(|bytes| MillisSinceEpoch(i64::from_le_bytes(bytes)))
                .unwrap_or(MillisSinceEpoch(0));
            let cached = state_db::managed_source(scope)
                .and_then(|source| file_state_cache::snapshot_mtime(&self.state_path, source))
                .unwrap_or(MillisSinceEpoch(0));
            self.own_mtime = stored.max(cached);
            return;
        }
        if let Ok(metadata) = self.state_path.join("tree_state").symlink_metadata()
            && let Ok(mtime) = mtime_from_metadata(&metadata)
        {
            self.own_mtime = mtime;
        } else {
            self.own_mtime = MillisSinceEpoch(0);
        }
    }

    fn exec_policy(&self) -> ExecChangePolicy {
        // Probing may create a temporary file. Only mutations need this policy;
        // reading the recorded tree must leave the working-copy directory alone.
        *self
            .exec_policy
            .get_or_init(|| ExecChangePolicy::new(self.exec_change_setting, &self.state_path))
    }

    fn managed_snapshot_boundary(&self) -> MillisSinceEpoch {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;

            let boundary = || {
                let cache = fs::metadata(&self.state_path).ok()?;
                let working = fs::metadata(&self.working_copy_path).ok()?;
                if cache.dev() != working.dev() {
                    return None;
                }
                // The timestamp must have the working filesystem's precision,
                // and precede the scan. A root database timestamp can advance
                // because of sibling modules and cannot provide this guard.
                let clock = tempfile::NamedTempFile::new_in(&self.state_path).ok()?;
                mtime_from_metadata(&clock.as_file().metadata().ok()?).ok()
            };
            boundary().unwrap_or(MillisSinceEpoch(0))
        }
        #[cfg(not(unix))]
        {
            // Without a same-filesystem timestamp proof, recheck racy entries.
            MillisSinceEpoch(0)
        }
    }

    async fn set_tree(&mut self, new_tree: &MergedTree) -> Result<(), BackendError> {
        self.set_tree_with_rules(new_tree, false).await
    }

    async fn set_tree_with_rules(
        &mut self,
        new_tree: &MergedTree,
        attribute_rules_unchanged: bool,
    ) -> Result<(), BackendError> {
        #[cfg(feature = "watchman")]
        {
            self.snapshot_proof = None;
        }
        #[cfg(feature = "git")]
        if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
            crate::lfs::state::reconcile_snapshot(
                backend,
                &self.cache_scope(),
                &self.tree,
                new_tree,
            )
            .await;
        }
        if self.tree.tree_ids_and_labels() != new_tree.tree_ids_and_labels() {
            self.file_states.snapshot_validated = false;
        }
        // Missing working-copy attributes fall back to the recorded tree, including
        // attributes outside sparse paths. Recheck policies after that fallback changes.
        let attributes = crate::repo_attributes::AttributesMatcher(&EverythingMatcher);
        if !attribute_rules_unchanged
            && !self
                .tree
                .cached_checkout_diff(new_tree)
                .is_some_and(|mut changes| changes.all(|(path, _)| !attributes.matches(&path)))
            && let Some(entry) = self.tree.diff(new_tree, &attributes).next().await
        {
            entry.values?;
            self.conversion_fingerprint = None;
            #[cfg(feature = "git")]
            {
                self.pending_lfs_checkout = None;
            }
        }
        #[cfg(feature = "git")]
        if self.tree.path_value(crate::lfs_manifest::path()).await?
            != new_tree.path_value(crate::lfs_manifest::path()).await?
        {
            self.pending_lfs_checkout = None;
        }
        self.tree = new_tree.clone();
        Ok(())
    }

    fn read(&mut self, tree_state_path: &Path, mut file: File) -> Result<(), TreeStateError> {
        self.update_own_mtime();
        let source = file_state_cache::source_signature(tree_state_path);
        let cached = source
            .filter(|_| state_db::cache_safe(&self.state_path))
            .and_then(|signature| file_state_cache::load(&self.state_path, signature));
        let (proto, file_states) =
            if let Some(cached) = cached {
                cached
            } else if state_db::is_database(&mut file).map_err(|source| {
                TreeStateError::ReadTreeState {
                    path: tree_state_path.to_owned(),
                    source,
                }
            })? {
                let (mut metadata, files) = state_db::load(tree_state_path).map_err(|source| {
                    TreeStateError::ReadTreeState {
                        path: tree_state_path.to_owned(),
                        source,
                    }
                })?;
                if let Some(source) = file_state_cache::source_signature(tree_state_path) {
                    file_state_cache::save(
                        &self.state_path,
                        &mut metadata,
                        files.all().data,
                        source,
                        false,
                        false,
                    );
                }
                (metadata, files)
            } else {
                let mut buf = Vec::new();
                file.read_to_end(&mut buf)
                    .map_err(|err| TreeStateError::ReadTreeState {
                        path: tree_state_path.to_owned(),
                        source: err,
                    })?;
                let mut proto = crate::protos::local_working_copy::TreeState::decode(&*buf)
                    .map_err(|err| TreeStateError::DecodeTreeState {
                        path: tree_state_path.to_owned(),
                        source: err,
                    })?;
                let file_states = FileStatesMap::from_proto(
                    mem::take(&mut proto.file_states),
                    proto.is_file_states_sorted,
                );
                proto.is_file_states_sorted = true;
                if let Some(source) = source
                    && file_state_cache::source_signature(tree_state_path) == Some(source)
                {
                    file_state_cache::save(
                        &self.state_path,
                        &mut proto,
                        file_states.all().data,
                        source,
                        false,
                        false,
                    );
                }
                (proto, file_states)
            };
        self.apply_state(proto, file_states);
        Ok(())
    }

    fn apply_state(
        &mut self,
        proto: crate::protos::local_working_copy::TreeState,
        file_states: FileStatesMap,
    ) {
        #[expect(deprecated)]
        if proto.tree_ids.is_empty() {
            self.tree = MergedTree::resolved(
                self.store.clone(),
                TreeId::new(proto.legacy_tree_id.clone()),
            );
        } else {
            let tree_ids_builder: MergeBuilder<TreeId> = proto
                .tree_ids
                .iter()
                .map(|id| TreeId::new(id.clone()))
                .collect();
            self.tree = MergedTree::new(
                self.store.clone(),
                tree_ids_builder.build(),
                ConflictLabels::from_vec(proto.conflict_labels),
            );
        }
        self.file_states = file_states;
        self.sparse_patterns = sparse_patterns_from_proto(proto.sparse_patterns.as_ref());
        self.watchman_clock = proto.watchman_clock;
        self.conversion_fingerprint = proto.conversion_fingerprint;
        #[cfg(feature = "git")]
        {
            self.pending_lfs_checkout = proto
                .pending_lfs_checkout
                .map(PendingLfsCheckout::from_encoded);
        }
    }

    /// Writes the tree state to the `tree_state` file in the state directory.
    #[expect(clippy::assigning_clones, clippy::field_reassign_with_default)]
    pub fn save(&mut self) -> Result<(), TreeStateError> {
        let mut proto: crate::protos::local_working_copy::TreeState = Default::default();
        proto.tree_ids = self
            .tree
            .tree_ids()
            .iter()
            .map(|id| id.to_bytes())
            .collect();
        proto.conflict_labels = self.tree.labels().as_slice().to_owned();
        // `FileStatesMap` is guaranteed to be sorted.
        proto.is_file_states_sorted = true;
        let mut sparse_patterns = crate::protos::local_working_copy::SparsePatterns::default();
        for path in &self.sparse_patterns {
            sparse_patterns
                .prefixes
                .push(path.as_internal_file_string().to_owned());
        }
        proto.sparse_patterns = Some(sparse_patterns);
        proto.watchman_clock = self.watchman_clock.clone();
        proto.conversion_fingerprint = self.conversion_fingerprint;
        #[cfg(feature = "git")]
        let borrowed_pending = self
            .pending_lfs_checkout
            .as_ref()
            .is_some_and(PendingLfsCheckout::is_encoded);
        #[cfg(feature = "git")]
        {
            proto.pending_lfs_checkout = self
                .pending_lfs_checkout
                .as_mut()
                .map(|pending| pending.take_encoded().unwrap_or_else(|| pending.encode()));
        }

        let rebuilt_base = self.file_states.rebuilt_base.take().filter(|rebuilt| {
            proto.pending_lfs_checkout.is_none()
                && self.file_states.cached.is_none()
                && self.file_states.dirty_rows.is_empty()
                && !self.file_states.reset_rows
                && self.owner_metadata.as_ref().and_then(state_db::managed_source)
                    == Some(rebuilt.source)
        });

        #[cfg(feature = "git")]
        let cache_eligible = self.file_states.all().data.len() >= file_state_cache::MIN_FILES;
        #[cfg(feature = "git")]
        let cached_pending = if cache_eligible
            && proto
                .pending_lfs_checkout
                .as_ref()
                .is_some_and(|bytes| !bytes.is_empty() && PendingLfsCheckout::can_rebuild(bytes))
        {
            // An absent record requests discovery. Keep reconstructible data
            // in the validated cache, avoiding a second durable copy on every
            // ordinary edit. Unknown extensions remain in the durable record.
            proto.pending_lfs_checkout.take()
        } else {
            None
        };
        self.update_own_mtime();
        // Checkout does not scan unchanged files. Retain their last proven boundary.
        let snapshot_mtime = self.next_snapshot_mtime.unwrap_or(self.own_mtime);
        let result = if let Some(scope) = &self.owner_metadata {
            state_db::save_managed(scope, &proto, &self.file_states).and_then(|()| {
                scope
                    .set_record(
                        "snapshot-mtime",
                        b"",
                        Some(snapshot_mtime.0.to_le_bytes().to_vec()),
                    )
                    .map_err(io::Error::other)
            })
        } else {
            state_db::save(&self.state_path, &proto, &self.file_states)
        }
        .map_err(|source| TreeStateError::WriteTreeState {
            path: self.state_path.clone(),
            source,
        });
        #[cfg(feature = "git")]
        if let Some(pending) = cached_pending {
            proto.pending_lfs_checkout = Some(pending);
        }
        if result.is_ok() && self.owner_metadata.is_none() {
            self.file_states.dirty_rows.clear();
            self.file_states.reset_rows = false;
        }
        if result.is_ok() && self.owner_metadata.is_some() {
            self.own_mtime = snapshot_mtime;
        }
        let source = result
            .as_ref()
            .ok()
            .and_then(|()| match &self.owner_metadata {
                Some(scope) => state_db::managed_source(scope),
                None => file_state_cache::source_signature(&self.state_path.join("tree_state")),
            });
        if let Some(source) = source {
            #[cfg(feature = "git")]
            let pending_unchanged = borrowed_pending;
            #[cfg(not(feature = "git"))]
            let pending_unchanged = false;
            let entries = self.file_states.all().data;
            let reused = rebuilt_base.is_some_and(|rebuilt| {
                file_state_cache::reuse_rebuilt_base(
                    &self.state_path,
                    &mut proto,
                    entries.len(),
                    rebuilt,
                    source,
                    self.file_states.snapshot_validated,
                )
                .unwrap_or(false)
            });
            if !reused {
                file_state_cache::save(
                    &self.state_path,
                    &mut proto,
                    entries,
                    source,
                    self.file_states.snapshot_validated,
                    pending_unchanged,
                );
            }
        }
        #[cfg(feature = "git")]
        if borrowed_pending {
            self.pending_lfs_checkout
                .as_mut()
                .unwrap()
                .restore_encoded(proto.pending_lfs_checkout.take().unwrap());
        }
        result?;
        #[cfg(feature = "watchman")]
        self.save_snapshot_proof();
        #[cfg(feature = "git")]
        if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
            crate::lfs::state::flush(backend);
        }
        Ok(())
    }

    fn reset_watchman(&mut self) {
        self.watchman_clock.take();
        #[cfg(feature = "watchman")]
        {
            self.snapshot_proof = None;
        }
    }

    /// Installs the root owner's query after it validates coverage for this module.
    #[cfg(feature = "watchman")]
    pub fn prepare_shared_watchman_query(
        &self,
        previous_clock: Option<crate::protos::local_working_copy::WatchmanClock>,
        config: WatchmanConfig,
        result: (watchman::Clock, Option<Vec<PathBuf>>),
    ) {
        let prepared = PreparedWatchmanQuery::prepare_shared(
            &self.state_path,
            self.owner_metadata.as_ref(),
            previous_clock,
            config,
            result,
        );
        *self.prepared_watchman_query.lock().unwrap() = Some(prepared);
    }

    /// Returns the latest filesystem-monitor cursor for this working copy.
    #[cfg(all(feature = "watchman", feature = "git"))]
    pub fn snapshot_coverage_clock(
        &self,
    ) -> Option<crate::protos::local_working_copy::WatchmanClock> {
        self.watchman_clock.clone()
    }

    /// Queries Watchman for files changed since the last recorded clock.
    ///
    /// Returns the new clock and the changed paths relative to the working
    /// copy root. If the paths are `None`, the whole working copy must be
    /// scanned.
    #[cfg(feature = "watchman")]
    #[instrument(skip(self))]
    pub async fn query_watchman(
        &self,
        config: &WatchmanConfig,
    ) -> Result<(watchman::Clock, Option<Vec<PathBuf>>), TreeStateError> {
        let _progress = self.store.progress().stage("Querying Watchman");
        snapshot_preflight::query_watchman(
            &self.working_copy_path,
            &self.state_path,
            self.owner_metadata.as_ref(),
            self.watchman_clock.as_ref(),
            &self.prepared_watchman_query,
            config,
        )
        .await
    }

    /// Returns whether a Watchman trigger is registered for the working copy.
    #[cfg(feature = "watchman")]
    #[instrument(skip(self))]
    pub async fn is_watchman_trigger_registered(
        &self,
        config: &WatchmanConfig,
    ) -> Result<bool, TreeStateError> {
        let tokio_fn = async || {
            let fsmonitor = watchman::Fsmonitor::init(&self.working_copy_path, config)
                .await
                .map_err(|err| TreeStateError::Fsmonitor(Box::new(err)))?;
            fsmonitor
                .is_trigger_registered()
                .await
                .map_err(|err| TreeStateError::Fsmonitor(Box::new(err)))
        };

        match tokio::runtime::Handle::try_current() {
            Ok(_handle) => tokio_fn().await,
            Err(_) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| TreeStateError::Fsmonitor(Box::new(err)))?;
                runtime.block_on(tokio_fn())
            }
        }
    }
}

/// Functions to snapshot local-disk files to the store.
impl TreeState {
    fn conversion_settings_fingerprint(&self, max_new_file_size: u64) -> u64 {
        self.target_eol_strategy.fingerprint() ^ max_new_file_size.rotate_left(17)
    }

    /// Look for changes to the working copy. If there are any changes, create
    /// a new tree from it.
    #[instrument(skip_all)]
    pub async fn snapshot(
        &mut self,
        options: &SnapshotOptions<'_>,
    ) -> Result<(bool, SnapshotStats), SnapshotError> {
        #[cfg(feature = "watchman")]
        {
            self.snapshot_proof = None;
        }
        self.snapshot_boundary_needed
            .store(false, AtomicOrdering::Relaxed);
        if self.owner_metadata.is_some() {
            self.next_snapshot_mtime = Some(self.managed_snapshot_boundary());
        }
        let was_validated = self.file_states.snapshot_validated;
        // Explicit track/untrack and managed modules can snapshot without a
        // caller-supplied path callback. Use the same counter in that case.
        let (is_dirty, stats) = if options.progress.is_none() && self.store.progress().is_enabled()
        {
            let scan = self.store.progress().start("Snapshotting", "files", None);
            let on_path = |_: &RepoPath| scan.advance(1);
            self.snapshot_files(&SnapshotOptions {
                progress: Some(&on_path),
                ..options.clone()
            })
            .await?
        } else {
            self.snapshot_files(options).await?
        };
        #[cfg(feature = "git")]
        {
            // Read-only discovery can rebuild missing derived summaries even
            // when no file state needs saving. Keep them for the next command.
            if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
                crate::lfs::state::flush(backend);
            }
        }
        if !is_dirty
            && matches!(self.fsmonitor_settings, FsmonitorSettings::None)
            && self.sparse_patterns.len() == 1
            && self.sparse_patterns[0].is_root()
            && self.snapshot_boundary_needed.load(AtomicOrdering::Relaxed)
            && let Some(boundary) = self.next_snapshot_mtime
        {
            if let Some(source) = self
                .owner_metadata
                .as_ref()
                .and_then(state_db::managed_source)
            {
                file_state_cache::save_snapshot_mtime(&self.state_path, source, boundary);
            }
            self.own_mtime = boundary;
        }
        if !is_dirty
            && was_validated != self.file_states.snapshot_validated
            && let Some(source) = match &self.owner_metadata {
                Some(scope) => state_db::managed_source(scope),
                None => file_state_cache::source_signature(&self.state_path.join("tree_state")),
            }
        {
            file_state_cache::update_validation(
                &self.state_path,
                source,
                self.file_states.snapshot_validated,
            );
        }
        #[cfg(feature = "watchman")]
        {
            self.record_snapshot_proof(options, &stats);
            if !is_dirty {
                self.save_snapshot_proof();
            }
        }
        Ok((is_dirty, stats))
    }

    async fn snapshot_files(
        &mut self,
        options: &SnapshotOptions<'_>,
    ) -> Result<(bool, SnapshotStats), SnapshotError> {
        let monitor = self
            .make_fsmonitor_matcher(&self.fsmonitor_settings, options.submodule_updates)
            .await?;
        if let Some(result) = self
            .snapshot_monitored_files(options, &monitor, true)
            .await?
        {
            return Ok(result);
        }

        // Reuse the original notification batch. Its clock precedes any changes
        // that raced with traversal.
        Ok(self
            .snapshot_monitored_files(options, &monitor, false)
            .await?
            .expect("only a narrowed scan can request a retry"))
    }

    async fn snapshot_monitored_files(
        &mut self,
        options: &SnapshotOptions<'_>,
        monitor: &FsmonitorMatcher,
        allow_narrowed_scan: bool,
    ) -> Result<Option<(bool, SnapshotStats)>, SnapshotError> {
        options.check_cancelled()?;
        let SnapshotOptions {
            cancelled,
            submodule_updates,
            base_ignores,
            progress,
            start_tracking_matcher,
            force_tracking_matcher,
            max_new_file_size,
        } = options;

        let sparse_matcher = self.sparse_matcher();
        let plain_submodule_updates = submodule_updates.iter().all(|(path, _)| {
            path.split().is_some_and(|(_, name)| {
                !matches!(
                    name.as_internal_str(),
                    ".gitignore" | ".gitattributes" | ".kklfs"
                )
            })
        });

        let mut is_dirty = false;
        let fingerprint = self.conversion_settings_fingerprint(*max_new_file_size);
        let policies_changed = self.conversion_fingerprint != Some(fingerprint);
        if policies_changed {
            // Initializing the policy cache alone does not dirty an empty tree.
            // The first file-state update will persist it with the snapshot.
            is_dirty |= self.conversion_fingerprint.is_some()
                || self.file_states.all().paths().next().is_some();
            self.conversion_fingerprint = Some(fingerprint);
        }

        let verified_attributes = monitor
            .verified_attributes
            .as_ref()
            .filter(|_| allow_narrowed_scan && !policies_changed && plain_submodule_updates);
        let fsmonitor_matcher = verified_attributes
            .map(|verified| verified.matcher.as_ref())
            .or(monitor.matcher.as_deref())
            .unwrap_or(&EverythingMatcher);

        let fsmonitor_matcher =
            if policies_changed && self.file_states.all().paths().next().is_some() {
                &EverythingMatcher as &dyn Matcher
            } else {
                fsmonitor_matcher
            };

        let matcher = IntersectionMatcher::new(
            sparse_matcher.as_ref(),
            UnionMatcher::new(fsmonitor_matcher, force_tracking_matcher),
        );
        if matcher.visit(RepoPath::root()).is_nothing() && plain_submodule_updates {
            // No need to load the current tree, set up channels, etc.
            if monitor.should_update_watchman_clock {
                is_dirty |= self.watchman_clock != monitor.watchman_clock;
                self.watchman_clock = monitor.watchman_clock.clone();
            }
            is_dirty |= self.apply_submodule_updates(submodule_updates).await?;
            return Ok(Some((is_dirty, SnapshotStats::default())));
        }

        #[cfg(feature = "git")]
        let has_lfs = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>().is_some();
        #[cfg(not(feature = "git"))]
        let has_lfs = false;
        let full_scan = matches!(self.fsmonitor_settings, FsmonitorSettings::None)
            && self.sparse_patterns.len() == 1
            && self.sparse_patterns[0].is_root();
        let probed_changes = if has_lfs
            && full_scan
            && !policies_changed
            && plain_submodule_updates
            && self.file_states.snapshot_validated
        {
            self.snapshot_changes(options)
        } else {
            None
        };
        options.check_cancelled()?;
        if probed_changes
            .as_ref()
            .is_some_and(|changes| changes.paths.is_empty())
        {
            is_dirty |= self.watchman_clock.take().is_some();
            is_dirty |= self.apply_submodule_updates(submodule_updates).await?;
            return Ok(Some((is_dirty, SnapshotStats::default())));
        }
        let probed_matcher = probed_changes
            .as_ref()
            .map(|changes| FilesMatcher::new(&changes.paths));
        let matcher = IntersectionMatcher::new(
            &matcher,
            probed_matcher
                .as_ref()
                .map_or(&EverythingMatcher as &dyn Matcher, |matcher| matcher),
        );
        let attributes = if has_lfs
            || matches!(
                self.target_eol_strategy.mode(),
                crate::eol::EolConversionMode::Attributes | crate::eol::EolConversionMode::Auto
            ) {
            Some(Arc::new(
                RepositoryAttributes::load(
                    &self.working_copy_path,
                    &self.tree,
                    AttributeSource::Worktree,
                    &matcher,
                )
                .await
                .map_err(|err| SnapshotError::Other {
                    message: "Failed to read project attributes".to_owned(),
                    err: err.into(),
                })?
                .with_verified_worktree_files(
                    verified_attributes.map(|verified| verified.files.clone()),
                ),
            ))
        } else {
            None
        };
        let mut file_replacements = monitor.matcher.is_some()
            && self.tree.tree_ids().is_resolved()
            && !policies_changed
            && submodule_updates.is_empty();
        // Unchanged, explicit LFS rules let us recover the old representation
        // from just the notified files. Verify the actual updates and the
        // attribute inputs before publishing anything derived from this scan.
        #[cfg(feature = "git")]
        let tracked_lfs = monitor.tracked_lfs.as_ref().filter(|paths| {
            has_lfs
                && allow_narrowed_scan
                && file_replacements
                && force_tracking_matcher.visit(RepoPath::root()).is_nothing()
                && !self.file_states.all().contains_path(crate::lfs_manifest::path())
                && paths.iter().all(|path| {
                    attributes
                        .as_ref()
                        .expect("LFS attributes loaded")
                        .at_path(path)
                        .is_ok_and(|attr| attr.lfs == Some(true))
                })
        });
        #[cfg(feature = "git")]
        let lfs = if has_lfs {
            Some(
                crate::lfs::WorkingCopyConversion::for_snapshot(
                    &self.store,
                    &self.working_copy_path,
                    &self.tree,
                    attributes.as_ref().expect("LFS attributes loaded").clone(),
                    (full_scan
                        && !policies_changed
                        && plain_submodule_updates
                        && self.file_states.snapshot_validated
                        && self.tree.tree_ids().is_resolved())
                    .then(|| {
                        // Unchanged rules only need the old representation of
                        // paths being rescanned. Rule changes need every old
                        // LFS path so removed rules can generate a manifest.
                        let states = self.file_states.all();
                        let entries = if let Some(changes) = &probed_changes {
                            Either::Left(changes.paths.iter().filter_map(|path| {
                                let path: &RepoPath = path.as_ref();
                                Some((path, states.get(path)?))
                            }))
                        } else {
                            Either::Right(states.iter())
                        };
                        entries
                            .filter(|(_, state)| {
                                state.conversion_policy == FileState::LFS_POLICY
                                    && state.is_regular_file()
                            })
                            .map(|(path, _)| path.to_owned())
                            .collect()
                    })
                    .or_else(|| tracked_lfs.cloned()),
                    probed_matcher.is_some() || tracked_lfs.is_some(),
                )
                .await
                .map_err(|err| SnapshotError::Other {
                    message: "Failed to read LFS policies".to_owned(),
                    err: err.into(),
                })?,
            )
        } else {
            None
        };
        let eol = attributes.as_ref().and_then(|attributes| {
            self.target_eol_strategy
                .rules_with_attributes(attributes.clone())
        });
        let probed_files = probed_changes
            .as_ref()
            .filter(|changes| !changes.has_deletions)
            .and_then(|changes| {
                let states = self.file_states.all();
                changes
                    .paths
                    .iter()
                    .map(|path| {
                        let (_, name) = path.split()?;
                        if matches!(
                            name.as_internal_str(),
                            ".gitignore" | ".gitattributes" | ".kklfs"
                        ) {
                            return None;
                        }

                        let state = states.get(path)?;
                        (matches!(state.file_type, FileType::Normal { .. })
                            && state.materialized_conflict_data.is_none())
                        .then_some((path.as_ref(), state))
                    })
                    .collect::<Option<Vec<_>>>()
            });

        let (tree_entries_tx, tree_entries_rx) = channel();
        let (file_states_tx, file_states_rx) = channel();
        let (untracked_paths_tx, untracked_paths_rx) = channel();
        let (invalid_utf8_paths_tx, invalid_utf8_paths_rx) = channel();
        let (deleted_files_tx, deleted_files_rx) = channel();

        #[cfg(feature = "git")]
        let blob_batch = {
            use jj_git_backend::snapshot_pack::MIN_BLOBS;

            let exact_path_count = if let Some(files) = &probed_files {
                Some(files.len())
            } else if !policies_changed
                && force_tracking_matcher.visit(RepoPath::root()).is_nothing()
            {
                monitor.exact_path_count
            } else {
                None
            };
            exact_path_count
                .is_none_or(|count| count >= MIN_BLOBS)
                .then(|| self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>())
                .flatten()
                .map(|backend| backend.snapshot_blob_batch())
        };
        let tracked_attributes = AtomicBool::new(true);
        trace_span!("traverse filesystem").in_scope(|| -> Result<(), SnapshotError> {
            let snapshotter = FileSnapshotter {
                tree_state: self,
                current_tree: &self.tree,
                matcher: &matcher,
                sparse_matcher: sparse_matcher.as_ref(),
                start_tracking_matcher,
                force_tracking_matcher,
                // Move tx sides so they'll be dropped at the end of the scope.
                tree_entries_tx,
                file_states_tx,
                untracked_paths_tx,
                invalid_utf8_paths_tx,
                deleted_files_tx,
                error: OnceLock::new(),
                progress: *progress,
                cancelled: *cancelled,
                max_new_file_size: *max_new_file_size,
                #[cfg(feature = "git")]
                lfs: lfs.as_ref(),
                #[cfg(feature = "git")]
                blob_batch: blob_batch.as_ref(),
                eol: eol.as_ref(),
                attributes: attributes.as_deref(),
                probe_changed: None,
                reported_attributes: (!monitor.attribute_paths.is_empty())
                    .then_some(&monitor.attribute_paths),
                tracked_attributes: &tracked_attributes,
            };
            // Here we use scope as a queue of per-directory jobs.
            rayon::scope(|scope| {
                if let Some(files) = &probed_files {
                    // The complete probe already handled directory membership and
                    // tracking rules. Re-stat selected existing files, retaining
                    // the ordinary read/write and racy-timestamp checks.
                    let snapshotter = &snapshotter;
                    for batch in files.chunks(32) {
                        snapshotter.spawn_ok(scope, move |_| {
                            snapshotter
                                .visit_tracked_files(
                                    batch.iter().map(|(path, state)| (*path, state.clone())),
                                )
                                .block_on()
                        });
                    }
                } else {
                    let directory_to_visit = DirectoryToVisit {
                        dir: RepoPathBuf::root(),
                        #[cfg(target_os = "macos")]
                        shared: None,
                        deletion_candidate: None,
                        disk_dir: self.working_copy_path.clone(),
                        git_ignore: base_ignores.clone(),
                        file_states: self.file_states.all(),
                    };
                    snapshotter.spawn_ok(scope, |scope| {
                        snapshotter.visit_directory(directory_to_visit, scope)
                    });
                }
            });
            snapshotter.into_result()
        })?;

        let stats = SnapshotStats {
            untracked_paths: untracked_paths_rx.into_iter().collect(),
            invalid_utf8_paths: invalid_utf8_paths_rx.into_iter().collect(),
        };
        let mut tree_builder =
            MergedTreeBuilder::new(self.tree.clone()).with_cache_scope(self.cache_scope());
        for (path, id) in *submodule_updates {
            if sparse_matcher.matches(path)
                && matches!(
                    self.tree.path_value(path).await?.as_normal(),
                    Some(TreeValue::GitSubmodule(_))
                )
            {
                tree_builder.set_or_remove(
                    path.to_owned(),
                    Some(TreeValue::GitSubmodule(id.clone())),
                );
            }
        }
        let mut attribute_rules_unchanged = verified_attributes.is_some();
        #[cfg_attr(not(feature = "git"), expect(unused_mut))]
        let mut deleted_files = trace_span!("process deleted tree entries")
            .in_scope(|| HashSet::from_iter(deleted_files_rx));
        if let Some(verified) = verified_attributes {
            for (path, bytes) in verified.files.iter() {
                if deleted_files.contains(path)
                    || self.read_worktree_attribute(path).as_deref() != Some(bytes.as_slice())
                {
                    return Ok(None);
                }
            }
            attribute_rules_unchanged &= !deleted_files.iter().any(|path| is_attributes_path(path));
        }
        file_replacements &= deleted_files.is_empty();
        #[cfg(feature = "git")]
        let mut touched_lfs = false;
        for (path, update) in tree_entries_rx {
            #[cfg(feature = "git")]
            if update.touches_lfs {
                if tracked_lfs.is_some_and(|paths| !paths.contains(&path)) {
                    return Ok(None);
                }

                touched_lfs = true;
            }

            file_replacements &= update.replaces_file && !has_snapshot_control_component(&path);
            let value = update.value;
            if let Some(verified) = verified_attributes
                && is_attributes_path(&path)
            {
                if let Some(expected) = verified.files.get(&path) {
                    if !self.attribute_value_matches(&path, &value, expected).await {
                        return Ok(None);
                    }
                } else {
                    attribute_rules_unchanged = false;
                }
            }
            tree_builder.set_or_remove_merge(path, value).unwrap();
        }
        #[cfg(feature = "git")]
        if tracked_lfs.is_some()
            && (!file_replacements
                || !attributes
                    .as_ref()
                    .expect("LFS attributes loaded")
                    .matches_tree(&self.tree)
                    .await
                    .unwrap_or(false))
        {
            return Ok(None);
        }

        is_dirty |= !deleted_files.is_empty();
        for file in &deleted_files {
            tree_builder.set_or_remove(file.clone(), None);
        }
        #[cfg(feature = "git")]
        if let Some(batch) = blob_batch {
            trace_span!("publish snapshot blob batch").in_scope(|| batch.finish())?;
        }
        let mut changed_file_states = file_states_rx.into_iter().collect_vec();
        #[cfg(feature = "git")]
        if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
            crate::lfs::state::begin_snapshot(backend, &self.cache_scope(), &self.tree);
        }
        let new_tree = tree_builder.write_tree().await?;
        #[cfg(feature = "git")]
        let scanned_tree_ids = new_tree.tree_ids().clone();
        #[cfg(feature = "git")]
        let new_tree = if let Some(lfs) = lfs {
            let result = async {
                let new_tree = lfs
                    .restore_ordinary_files(&new_tree, eol.as_ref(), &self.target_eol_strategy)
                    .await?;
                let manifest = lfs
                    .into_snapshot_manifest(
                        &self.working_copy_path,
                        &new_tree,
                        file_replacements
                            && !touched_lfs
                            && new_tree.tree_ids() == &scanned_tree_ids,
                    )
                    .await?;
                let tree = manifest.write_tree(&new_tree).await?;
                let path = crate::lfs_manifest::path();
                if sparse_matcher.matches(path) {
                    if let Some(metadata) = manifest.write_worktree(&self.working_copy_path)? {
                        let state = file_state(&metadata)
                            .map_err(io::Error::other)?
                            .expect("generated manifest is a regular file");
                        deleted_files.remove(path);
                        if self.file_states.all().get(path).as_ref() != Some(&state) {
                            changed_file_states.push((path.to_owned(), state));
                        }
                    } else if self.file_states.all().contains_path(path) {
                        deleted_files.insert(path.to_owned());
                    }
                }
                Ok::<_, io::Error>(tree)
            }
            .await;
            result.map_err(|err| SnapshotError::Other {
                message: "Failed to update .kklfs".to_owned(),
                err: err.into(),
            })?
        } else {
            new_tree
        };
        #[cfg(feature = "git")]
        {
            file_replacements &= new_tree.tree_ids() == &scanned_tree_ids;
        }
        attribute_rules_unchanged |= file_replacements;

        #[cfg(feature = "git")]
        if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
            crate::lfs::state::finish_snapshot(backend, &self.cache_scope(), &new_tree).await;
        }
        changed_file_states.sort_unstable_by(|(path1, _), (path2, _)| path1.cmp(path2));
        is_dirty |= !changed_file_states.is_empty() || !deleted_files.is_empty();
        self.file_states
            .merge_in(changed_file_states, &deleted_files);
        is_dirty |= new_tree.tree_ids_and_labels() != self.tree.tree_ids_and_labels();
        self.set_tree_with_rules(
            &new_tree,
            probed_matcher.is_some() || attribute_rules_unchanged,
        )
        .await?;
        if cfg!(debug_assertions) {
            let tree_paths: HashSet<_> = self
                .tree
                .entries_matching(sparse_matcher.as_ref())
                .filter_map(async |(path, result)| result.is_ok().then_some(path))
                .collect()
                .await;
            let file_states = self.file_states.all();
            let state_paths: HashSet<_> = file_states.paths().map(|path| path.to_owned()).collect();
            assert_eq!(state_paths, tree_paths);
        }
        // Since untracked paths aren't cached in the tree state, we'll need to
        // rescan the working directory changes to report or track them later.
        // TODO: store untracked paths and update watchman_clock?
        // A failed monitor query has no clock and causes a full scan. Clear the
        // old clock after that scan even if it found untracked paths.
        if monitor.should_update_watchman_clock {
            if (stats.untracked_paths.is_empty() && stats.invalid_utf8_paths.is_empty())
                || monitor.watchman_clock.is_none()
            {
                is_dirty |= self.watchman_clock != monitor.watchman_clock;
                self.watchman_clock = monitor.watchman_clock.clone();
            } else {
                tracing::info!("not updating watchman clock because there are untracked files");
            }
        }
        self.file_states.snapshot_validated = has_lfs
            && full_scan
            && tracked_attributes.load(AtomicOrdering::Relaxed)
            && self.conversion_fingerprint == Some(fingerprint)
            && match attributes.as_ref() {
                Some(attributes) => attributes.matches_tree(&self.tree).await.unwrap_or(false),
                None => true,
            };
        Ok(Some((is_dirty, stats)))
    }

    async fn apply_submodule_updates(
        &mut self,
        updates: &[(RepoPathBuf, CommitId)],
    ) -> Result<bool, SnapshotError> {
        if updates.is_empty() {
            return Ok(false);
        }
        let sparse = self.sparse_matcher();
        let mut builder =
            MergedTreeBuilder::new(self.tree.clone()).with_cache_scope(self.cache_scope());
        for (path, id) in updates {
            if sparse.matches(path)
                && matches!(
                    self.tree.path_value(path).await?.as_normal(),
                    Some(TreeValue::GitSubmodule(_))
                )
            {
                builder.set_or_remove(path.clone(), Some(TreeValue::GitSubmodule(id.clone())));
            }
        }
        #[cfg(feature = "git")]
        if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
            crate::lfs::state::begin_snapshot(backend, &self.cache_scope(), &self.tree);
        }
        let tree = builder.write_tree().await?;
        let changed = tree.tree_ids_and_labels() != self.tree.tree_ids_and_labels();
        #[cfg(feature = "git")]
        if let Some(backend) = self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>() {
            crate::lfs::state::finish_snapshot(backend, &self.cache_scope(), &tree).await;
        }
        // Gitlink IDs do not change ordinary file states or conversion rules.
        let validated = self.file_states.snapshot_validated;
        self.set_tree_with_rules(&tree, true).await?;
        self.file_states.snapshot_validated = validated;
        Ok(changed)
    }

    fn snapshot_changes(&self, options: &SnapshotOptions<'_>) -> Option<SnapshotChanges> {
        // A clean tree can finish entirely in this probe. Keep its visited
        // files separate from the paths a subsequent snapshot processes.
        let scan = self
            .store
            .progress()
            .start("Checking working copy", "files", None);
        let count = |path: &RepoPath| scan.advance_with_detail(path.as_internal_file_string());
        let changed = AtomicBool::new(false);
        let tracked_attributes = AtomicBool::new(true);
        let (tree_entries_tx, tree_entries_rx) = channel();
        let (file_states_tx, file_states_rx) = channel();
        let (untracked_paths_tx, untracked_paths_rx) = channel();
        let (invalid_utf8_paths_tx, invalid_utf8_paths_rx) = channel();
        let (deleted_files_tx, deleted_files_rx) = channel();
        let result = trace_span!("traverse filesystem").in_scope(|| {
            let snapshotter = FileSnapshotter {
                tree_state: self,
                current_tree: &self.tree,
                matcher: &EverythingMatcher,
                sparse_matcher: &EverythingMatcher,
                start_tracking_matcher: options.start_tracking_matcher,
                force_tracking_matcher: options.force_tracking_matcher,
                tree_entries_tx,
                file_states_tx,
                untracked_paths_tx,
                invalid_utf8_paths_tx,
                deleted_files_tx,
                error: OnceLock::new(),
                cancelled: options.cancelled,
                progress: self.store.progress().is_enabled().then_some(&count),
                max_new_file_size: options.max_new_file_size,
                #[cfg(feature = "git")]
                lfs: None,
                #[cfg(feature = "git")]
                blob_batch: None,
                eol: None,
                attributes: None,
                probe_changed: Some(&changed),
                reported_attributes: None,
                tracked_attributes: &tracked_attributes,
            };
            rayon::scope(|scope| {
                snapshotter.spawn_ok(scope, |scope| {
                    snapshotter.visit_directory(
                        DirectoryToVisit {
                            dir: RepoPathBuf::root(),
                            #[cfg(target_os = "macos")]
                            shared: None,
                            deletion_candidate: None,
                            disk_dir: self.working_copy_path.clone(),
                            git_ignore: options.base_ignores.clone(),
                            file_states: self.file_states.all(),
                        },
                        scope,
                    )
                });
            });
            snapshotter.into_result()
        });
        if result.is_err()
            || changed.load(AtomicOrdering::Relaxed)
            || !tracked_attributes.load(AtomicOrdering::Relaxed)
            || tree_entries_rx.try_recv().is_ok()
            || untracked_paths_rx.try_recv().is_ok()
            || invalid_utf8_paths_rx.try_recv().is_ok()
        {
            return None;
        }
        let deleted: Vec<_> = deleted_files_rx.into_iter().collect();
        if deleted.iter().any(|path| {
            path.as_internal_file_string() == ".kklfs"
                || path
                    .split()
                    .is_some_and(|(_, name)| name.as_internal_str() == ".gitattributes")
        }) {
            return None;
        }
        let has_deletions = !deleted.is_empty();
        let paths = file_states_rx
            .into_iter()
            .map(|(path, _)| path)
            .chain(deleted)
            .collect();
        Some(SnapshotChanges {
            paths,
            has_deletions,
        })
    }

    fn read_worktree_attribute(&self, path: &RepoPath) -> Option<Vec<u8>> {
        let disk_path = path.to_fs_path(&self.working_copy_path).ok()?;
        if !fs::symlink_metadata(&disk_path).ok()?.is_file() {
            return None;
        }
        #[cfg(unix)]
        let mut file = {
            use rustix::fs::Mode;
            use rustix::fs::OFlags;
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            File::from(rustix::fs::open(disk_path, flags, Mode::empty()).ok()?)
        };
        #[cfg(not(unix))]
        let mut file = File::open(disk_path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    async fn attribute_value_matches(
        &self,
        path: &RepoPath,
        value: &MergedTreeValue,
        expected: &[u8],
    ) -> bool {
        let Some(TreeValue::File { id, .. }) = value.as_normal() else {
            return false;
        };
        let Ok(mut reader) = self.store.read_file(path, id).await else {
            return false;
        };
        let mut recorded = Vec::new();
        reader.read_to_end(&mut recorded).await.is_ok()
            && crate::repo_attributes::same_rules(&recorded, expected)
    }

    #[instrument(skip_all)]
    async fn make_fsmonitor_matcher(
        &self,
        fsmonitor_settings: &FsmonitorSettings,
        submodule_updates: &[(RepoPathBuf, CommitId)],
    ) -> Result<FsmonitorMatcher, SnapshotError> {
        let (watchman_clock, changed_files) = match fsmonitor_settings {
            FsmonitorSettings::None => (None, None),
            FsmonitorSettings::Test { changed_files } => (None, Some(changed_files.clone())),
            #[cfg(feature = "watchman")]
            FsmonitorSettings::Watchman(config) => match self.query_watchman(config).await {
                Ok((watchman_clock, changed_files)) => (Some(watchman_clock.into()), changed_files),
                Err(err) => {
                    tracing::warn!(?err, "Failed to query filesystem monitor");
                    (None, None)
                }
            },
            #[cfg(not(feature = "watchman"))]
            FsmonitorSettings::Watchman(_) => {
                return Err(SnapshotError::Other {
                    message: "Failed to query the filesystem monitor".to_string(),
                    err: "Cannot query Watchman because kk was not compiled with the `watchman` \
                          feature (consider disabling `fsmonitor.backend`)"
                        .into(),
                });
            }
        };
        // Do not advance the clock when the monitor reports no changed paths.
        // This avoids rewriting the tree state just to save the new clock.
        // Reusing the older clock may make a later query do more work, but it
        // cannot omit changes.
        let should_update_watchman_clock = changed_files
            .as_ref()
            .is_none_or(|changed_files| !changed_files.is_empty());
        let mut verified_attributes = None;
        let mut attribute_paths = HashSet::new();
        #[cfg(feature = "git")]
        let mut exact_path_count = None;
        #[cfg(feature = "git")]
        let mut tracked_lfs = None;
        let matcher: Option<Box<dyn Matcher>> = match changed_files {
            None => None,
            Some(changed_files) => {
                let Ok(paths) = changed_files
                    .iter()
                    .map(|path| RepoPathBuf::from_relative_path(path))
                    .collect::<Result<Vec<_>, _>>()
                else {
                    // An unrepresentable notification still denotes a change.
                    // Scan it to preserve invalid-filename diagnostics.
                    return Ok(FsmonitorMatcher {
                        matcher: None,
                        #[cfg(feature = "git")]
                        exact_path_count: None,
                        #[cfg(feature = "git")]
                        tracked_lfs: None,
                        verified_attributes: None,
                        attribute_paths,
                        watchman_clock,
                        should_update_watchman_clock,
                    });
                };
                let submodules = PrefixMatcher::new(submodule_updates.iter().map(|(path, _)| path));
                let submodule_roots: HashSet<_> =
                    submodule_updates.iter().map(|(path, _)| path).collect();
                let repo_paths = paths
                    .into_iter()
                    .filter(|path| !submodules.matches(path) || submodule_roots.contains(path))
                    .collect_vec();
                #[cfg(target_os = "macos")]
                let repo_paths = case_aliases::add_monitor_aliases(
                    repo_paths,
                    &self.working_copy_path,
                    self.file_states.all(),
                );
                let mut rule_prefixes = Vec::new();
                let mut verified_files = BTreeMap::new();
                let mut unverified_prefixes = Vec::new();
                let full_checkout =
                    self.sparse_patterns.len() == 1 && self.sparse_patterns[0].is_root();
                for path in &repo_paths {
                    let Some((parent, basename)) = path.split() else {
                        continue;
                    };
                    if !matches!(
                        basename.as_internal_str(),
                        ".gitignore" | ".gitattributes" | ".kklfs"
                    ) {
                        continue;
                    }
                    rule_prefixes.push(parent.to_owned());
                    if is_attributes_path(path) {
                        attribute_paths.insert(path.clone());
                        if full_checkout
                            && let Some(bytes) = self.read_worktree_attribute(path)
                            && let Ok(value) = self.tree.path_value(path).await
                            && self.attribute_value_matches(path, &value, &bytes).await
                        {
                            verified_files.insert(path.clone(), bytes);
                            continue;
                        }
                    }
                    unverified_prefixes.push(parent.to_owned());
                }

                if !verified_files.is_empty() {
                    verified_attributes = Some(VerifiedAttributeMatcher {
                        matcher: Box::new(UnionMatcher::new(
                            FilesMatcher::new(&repo_paths),
                            PrefixMatcher::new(unverified_prefixes),
                        )),
                        files: Arc::new(verified_files),
                    });
                }
                let files = FilesMatcher::new(&repo_paths);
                #[cfg(feature = "git")]
                if rule_prefixes.is_empty() {
                    exact_path_count = Some(repo_paths.len());
                    if full_checkout && !repo_paths.is_empty() {
                        tracked_lfs =
                            tracked_lfs_paths(self.file_states.all(), &repo_paths, &files);
                    }
                }

                let matcher: Box<dyn Matcher> = if rule_prefixes.is_empty() {
                    Box::new(files)
                } else {
                    Box::new(UnionMatcher::new(files, PrefixMatcher::new(rule_prefixes)))
                };

                Some(matcher)
            }
        };
        Ok(FsmonitorMatcher {
            matcher,
            #[cfg(feature = "git")]
            exact_path_count,
            #[cfg(feature = "git")]
            tracked_lfs,
            verified_attributes,
            attribute_paths,
            watchman_clock,
            should_update_watchman_clock,
        })
    }
}

#[cfg(feature = "git")]
fn tracked_lfs_paths(
    states: FileStates<'_>,
    paths: &[RepoPathBuf],
    files: &FilesMatcher,
) -> Option<BTreeSet<RepoPathBuf>> {
    let mut lfs = BTreeSet::new();
    for path in paths {
        let (_, name) = path.split()?;
        if has_snapshot_control_component(path)
            || name.as_internal_str().eq_ignore_ascii_case(".gitmodules")
        {
            return None;
        }

        let Some(state) = states.get(path) else {
            // Recreating a file can also notify its parent directory. Keep
            // both in the matcher. Every leaf must still have a file state,
            // and the scan below rejects actual deletions and type changes.
            if files.visit(path).is_nothing() {
                return None;
            }

            continue;
        };
        if state.conversion_policy == 0 || !state.is_regular_file() {
            return None;
        }

        if state.conversion_policy == FileState::LFS_POLICY {
            lfs.insert(path.clone());
        }
    }

    Some(lfs)
}

fn checkout_preserves_coverage(
    path: &RepoPath,
    before: &MergedTreeValue,
    after: &MaterializedTreeValue,
    state: Option<&FileState>,
    lfs_match: Option<bool>,
) -> bool {
    let Some((_, name)) = path.split() else {
        return false;
    };
    if [".gitignore", ".gitattributes", ".kklfs", ".gitmodules", ".lfsconfig"]
        .iter()
        .any(|control| name.as_internal_str().eq_ignore_ascii_case(control))
    {
        return false;
    }

    // A pin replacement does not touch the owner's files. Each module
    // independently validates its checkout and file-state token.
    if matches!(before.as_normal(), Some(TreeValue::GitSubmodule(_)))
        && matches!(after, MaterializedTreeValue::GitSubmodule(_))
    {
        return state.is_none_or(|state| state.file_type == FileType::GitSubmodule);
    }

    // A replacement under the same LFS policy can carry the old clock.
    // Never transfer coverage across a conversion or a conflict.
    if lfs_match == Some(true) {
        return matches!(before.as_normal(), Some(TreeValue::File { .. }))
            && matches!(after, MaterializedTreeValue::File(_))
            && state.is_some_and(|state| {
                state.conversion_policy == FileState::LFS_POLICY && state.is_regular_file()
            });
    }

    matches!(
        before.as_resolved(),
        Some(None | Some(TreeValue::File { .. }))
    ) && matches!(
        after,
        MaterializedTreeValue::Absent | MaterializedTreeValue::File(_)
    ) && state.is_none_or(|state| {
        state.conversion_policy != FileState::LFS_POLICY && state.is_regular_file()
    })
}

fn is_attributes_path(path: &RepoPath) -> bool {
    path.split()
        .is_some_and(|(_, name)| name.as_internal_str() == ".gitattributes")
}

fn has_snapshot_control_component(path: &RepoPath) -> bool {
    path.components().any(|name| {
        matches!(
            name.as_internal_str(),
            ".gitattributes" | ".gitignore" | ".kklfs" | ".lfsconfig"
        )
    })
}

struct SnapshotChanges {
    paths: BTreeSet<RepoPathBuf>,
    // Deletions may mean an ignored nested repository, not a missing file.
    has_deletions: bool,
}

struct DirectoryToVisit<'a> {
    #[cfg(target_os = "macos")]
    shared: Option<Arc<case_aliases::SharedDirectory>>,
    dir: RepoPathBuf,
    disk_dir: PathBuf,
    git_ignore: Arc<GitIgnoreFile>,
    file_states: FileStates<'a>,
    deletion_candidate: Option<RepoPathComponentBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PresentDirEntryKind {
    Dir,
    File,
}

#[derive(Clone, Debug, Default)]
struct PresentDirEntries {
    dirs: HashSet<String>,
    files: HashSet<String>,
}

/// Helper to scan local-disk directories and files in parallel.
struct FileSnapshotter<'a> {
    tree_state: &'a TreeState,
    current_tree: &'a MergedTree,
    matcher: &'a dyn Matcher,
    sparse_matcher: &'a dyn Matcher,
    start_tracking_matcher: &'a dyn Matcher,
    force_tracking_matcher: &'a dyn Matcher,
    tree_entries_tx: Sender<(RepoPathBuf, SnapshotTreeUpdate)>,
    file_states_tx: Sender<(RepoPathBuf, FileState)>,
    untracked_paths_tx: Sender<(RepoPathBuf, UntrackedReason)>,
    invalid_utf8_paths_tx: Sender<(RepoPathBuf, OsString)>,
    deleted_files_tx: Sender<RepoPathBuf>,
    error: OnceLock<SnapshotError>,
    cancelled: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    progress: Option<&'a SnapshotProgress<'a>>,
    max_new_file_size: u64,
    #[cfg(feature = "git")]
    lfs: Option<&'a crate::lfs::WorkingCopyConversion>,
    #[cfg(feature = "git")]
    blob_batch: Option<&'a jj_git_backend::snapshot_pack::Batch<'a>>,
    eol: Option<&'a crate::eol::EolRules>,
    attributes: Option<&'a RepositoryAttributes>,
    probe_changed: Option<&'a AtomicBool>,
    reported_attributes: Option<&'a HashSet<RepoPathBuf>>,
    tracked_attributes: &'a AtomicBool,
}

struct SnapshotTreeUpdate {
    value: MergedTreeValue,
    replaces_file: bool,
    #[cfg(feature = "git")]
    touches_lfs: bool,
}

#[derive(Clone, Copy, Default)]
struct SnapshotConversion {
    is_lfs: bool,
    #[cfg(feature = "git")]
    was_recorded_lfs: bool,
    eol: Option<crate::eol::EolPolicy>,
}

impl FileSnapshotter<'_> {
    fn has_lfs_conversion(&self) -> bool {
        #[cfg(feature = "git")]
        {
            self.lfs.is_some()
        }
        #[cfg(not(feature = "git"))]
        {
            false
        }
    }

    async fn clean_file<'a>(
        &self,
        path: &RepoPath,
        contents: impl AsyncRead + Send + Unpin + 'a,
        conversion: SnapshotConversion,
    ) -> io::Result<Box<dyn AsyncRead + Send + Unpin + 'a>> {
        if let Some(policy) = conversion.eol {
            return policy.clean(contents, self.current_tree, path).await;
        }
        self.tree_state
            .target_eol_strategy
            .convert_eol_for_snapshot(contents)
            .await
    }

    fn spawn_ok<'scope, F>(&'scope self, scope: &rayon::Scope<'scope>, body: F)
    where
        F: FnOnce(&rayon::Scope<'scope>) -> Result<(), SnapshotError> + Send + 'scope,
    {
        scope.spawn(|scope| {
            if self.error.get().is_some()
                || self
                    .probe_changed
                    .is_some_and(|changed| changed.load(AtomicOrdering::Relaxed))
            {
                return;
            }
            match body(scope) {
                Ok(()) => {}
                Err(err) => self.error.set(err).unwrap_or(()),
            }
        });
    }

    /// Extracts the result of the snapshot.
    fn into_result(self) -> Result<(), SnapshotError> {
        match self.error.into_inner() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Visits the directory entries, spawns jobs to recurse into sub
    /// directories.
    fn visit_directory<'scope>(
        &'scope self,
        directory_to_visit: DirectoryToVisit<'scope>,
        scope: &rayon::Scope<'scope>,
    ) -> Result<(), SnapshotError> {
        if self.cancelled.is_some_and(|cancel| cancel()) {
            return Err(SnapshotError::Cancelled);
        }
        let DirectoryToVisit {
            #[cfg(target_os = "macos")]
            shared,
            dir,
            disk_dir,
            mut git_ignore,
            file_states,
            deletion_candidate,
        } = directory_to_visit;

        #[cfg(target_os = "macos")]
        let owned_entries;
        #[cfg(target_os = "macos")]
        let entries = if let Some(shared) = &shared {
            shared.entries(&disk_dir)
        } else {
            owned_entries = case_aliases::read_entries(&disk_dir);
            owned_entries
                .as_ref()
                .map_err(|err| io::Error::new(err.kind(), err.to_string()))
        };
        #[cfg(not(target_os = "macos"))]
        let entries = disk_dir.read_dir().and_then(|entries| {
            entries
                .map(|entry| {
                    entry.map(|entry| {
                        let name = entry.file_name();
                        (entry, name)
                    })
                })
                .collect::<io::Result<Vec<_>>>()
        });
        let dir_entries = match entries {
            Ok(entries) => entries,
            Err(_) if !dir.is_root() && has_nested_repository(&disk_dir) => {
                self.emit_deleted_files(&dir, file_states, &PresentDirEntries::default());
                return Ok(());
            }
            Err(err) => {
                return Err(SnapshotError::Other {
                    message: format!("Failed to read directory {}", disk_dir.display()),
                    err: err.into(),
                });
            }
        };
        // Unix directory names without dots or non-ASCII bytes cannot alias a
        // reserved metadata name. Keep filesystem lookup for possible aliases.
        let may_have_metadata = !cfg!(unix)
            || dir_entries.iter().any(|(_, name)| {
                let bytes = name.as_encoded_bytes();
                bytes.first() == Some(&b'.') || !bytes.is_ascii()
            });
        if !dir.is_root() && may_have_metadata && has_nested_repository(&disk_dir) {
            self.emit_deleted_files(&dir, file_states, &PresentDirEntries::default());
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        let mut dir_entries = dir_entries;
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(changed) = self.probe_changed
            && !may_have_metadata
            && self.probe_tracked_files(&dir, &mut dir_entries, file_states, changed)?
        {
            return Ok(());
        }

        let git_ignore_file_name = RepoPathComponent::new(".gitignore").expect("static string");
        if let Some(git_ignore_contents) = self
            .read_gitignore(&disk_dir, &dir, git_ignore_file_name)
            .block_on()?
        {
            let git_ignore_disk_path = disk_dir.join(git_ignore_file_name.as_internal_str());
            git_ignore = git_ignore.chain(&dir, &git_ignore_disk_path, &git_ignore_contents)?;
        }
        let attributes = self
            .attributes
            .map(|attributes| attributes.directory_rules_for_scan(&dir, !may_have_metadata))
            .transpose()
            .map_err(|err| SnapshotError::Other {
                message: format!("Failed to read project attributes in {dir:?}"),
                err: err.into(),
            })?;
        #[cfg(target_os = "macos")]
        let aliases = case_aliases::DirectoryAliases::default();
        #[cfg(target_os = "macos")]
        let local_routes;
        #[cfg(target_os = "macos")]
        let routes = if let Some(shared) = &shared {
            shared.routes(
                &self.tree_state.working_copy_path,
                self.tree_state.file_states.all(),
                dir_entries,
            )
        } else {
            local_routes = case_aliases::routes(
                &self.tree_state.working_copy_path,
                &dir,
                std::slice::from_ref(&dir),
                self.tree_state.file_states.all(),
                dir_entries,
                false,
            );
            &local_routes
        };
        #[cfg(not(target_os = "macos"))]
        let entries = dir_entries.par_iter_mut().with_min_len(100);
        #[cfg(target_os = "macos")]
        let entries = dir_entries.par_iter().with_min_len(100);
        #[cfg(target_os = "macos")]
        let entries = entries.flat_map_iter(|(entry, name)| {
            if let Some(paths) = routes.get(name) {
                let dir = &dir;
                Either::Left(paths.iter().filter_map(move |(path, child)| {
                    let (parent, name) = path.split()?;
                    (parent == dir.as_ref())
                        .then(|| (entry, OsString::from(name.as_internal_str()), child.clone()))
                }))
            } else {
                Either::Right(std::iter::once((entry, name.clone(), None)))
            }
        });
        let (dirs, files) = entries
            .map_init(
                || (gix_attributes::search::Outcome::default(), None),
                |(outcome, parent_tree), item| {
                    #[cfg(target_os = "macos")]
                    let (entry, name, child) = item;
                    #[cfg(not(target_os = "macos"))]
                    let (entry, name) = item;
                    #[cfg(not(target_os = "macos"))]
                    let name = std::mem::take(name);
                    self.process_dir_entry(
                        &dir,
                        &git_ignore,
                        file_states,
                        (entry, name),
                        #[cfg(target_os = "macos")]
                        child,
                        #[cfg(target_os = "macos")]
                        &aliases,
                        scope,
                        attributes.as_deref().map(|rules| (rules, outcome)),
                        parent_tree,
                    )
                    .block_on()
                    .transpose()
                },
            )
            .flatten()
            .map(|item| match item {
                Ok((PresentDirEntryKind::Dir, name)) => Ok(Either::Left(name)),
                Ok((PresentDirEntryKind::File, name)) => Ok(Either::Right(name)),
                Err(err) => Err(err),
            })
            .collect::<Result<_, _>>()?;
        let present_entries = PresentDirEntries { dirs, files };
        if self
            .probe_changed
            .is_some_and(|changed| changed.load(AtomicOrdering::Relaxed))
        {
            return Ok(());
        }
        let file_states = if let Some(name) = deletion_candidate.as_deref()
            && file_states.paths().next() != Some(dir.as_ref())
        {
            // The visit excludes every other child. A tracked file at the directory
            // path itself does not belong to the visit and needs the full check.
            if present_entries.files.contains(name.as_internal_str()) {
                return Ok(());
            }
            let Some(position) = file_states.exact_position_at(&dir, name) else {
                return Ok(());
            };
            FileStates {
                data: file_states.data.slice(position..position + 1),
            }
        } else {
            file_states
        };
        self.emit_deleted_files(&dir, file_states, &present_entries);
        Ok(())
    }

    /// The full probe visits every path. If all names are already tracked
    /// files and no metadata names are possible, neither ignore rules nor
    /// a second traversal for deletions can change the set to check.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn probe_tracked_files(
        &self,
        dir: &RepoPath,
        entries: &mut [(DirEntry, OsString)],
        states: FileStates<'_>,
        changed: &AtomicBool,
    ) -> Result<bool, SnapshotError> {
        use rayon::slice::ParallelSliceMut as _;

        if entries.is_empty() || entries.len() != states.data.len() {
            return Ok(false);
        }

        let prefix = dir.as_internal_file_string().len() + usize::from(!dir.is_root());
        entries.par_sort_unstable_by(|a, b| a.1.cmp(&b.1));
        // Confirm the entire directory before reporting any changes. A
        // rename can keep the count, as can a file replaced by a directory.
        if !entries.iter().enumerate().all(|(i, (entry, name))| {
            states.data.entry(i).path.as_bytes().get(prefix..) == Some(name.as_encoded_bytes())
                && entry.file_type().is_ok_and(|kind| !kind.is_dir())
        }) {
            return Ok(false);
        }

        entries
            .par_iter_mut()
            .with_min_len(100)
            .enumerate()
            .try_for_each(|(i, (entry, _))| {
                if self.cancelled.is_some_and(|cancel| cancel()) {
                    return Err(SnapshotError::Cancelled);
                }

                if changed.load(AtomicOrdering::Relaxed) {
                    return Ok(());
                }

                let row = states.data.entry(i);
                let current = row.file_state();
                if current.file_type == FileType::GitSubmodule {
                    return Ok(());
                }

                let path = RepoPath::from_internal_string(row.path).unwrap();
                if let Some(progress) = self.progress {
                    progress(path);
                }

                if let Some(new) = file_state(&entry_metadata(entry)?)
                    .map_err(|err| snapshot_error_for_mtime_out_of_range(err, &entry.path()))?
                {
                    self.probe_file_state(path, Some(&current), new);
                } else {
                    self.deleted_files_tx.send(path.to_owned()).ok();
                }

                Ok(())
            })?;
        Ok(true)
    }

    fn probe_file_state(&self, path: &RepoPath, current: Option<&FileState>, mut new: FileState) {
        if let Some(current) = current {
            new.conversion_policy = current.conversion_policy;
            if new.is_clean(current) && current.mtime < self.tree_state.own_mtime {
                return;
            }
        }

        self.file_states_tx.send((path.to_owned(), new)).ok();
    }

    /// Loads the ignore file named `file_name` and returns its contents if it
    /// exists, supports sparse working copies.
    ///
    /// * `disk_dir` is the directory on disk containing the ignore file
    /// * `repo_dir` is the corresponding repo directory used to acquire the
    ///   fallback ignore file if it is excluded by the sparse patterns.
    /// * `file_name` is the name of the ignore file (e.g. `.gitignore`)
    ///
    /// If the file isn't materialized on disk because it is excluded by the sparse
    /// patterns, it is read from the repository directory instead to make sure
    /// that ignored files are not tracked.
    ///
    /// Function also applies special handling for symlinks, `.gitignore` files are only
    /// processed if they are regular files, symlinks and other filesystem entities are
    /// explicitly ignored.
    async fn read_gitignore(
        &self,
        disk_dir: &Path,
        repo_dir: &RepoPath,
        file_name: &RepoPathComponent,
    ) -> Result<Option<Vec<u8>>, SnapshotError> {
        read_gitignore(
            self.store(),
            self.current_tree,
            self.sparse_matcher,
            disk_dir,
            repo_dir,
            file_name,
        )
        .await
    }

    async fn process_dir_entry<'scope>(
        &'scope self,
        dir: &RepoPath,
        git_ignore: &Arc<GitIgnoreFile>,
        file_states: FileStates<'scope>,
        entry: (&DirEntry, OsString),
        #[cfg(target_os = "macos")] shared: Option<Arc<case_aliases::SharedDirectory>>,
        #[cfg(target_os = "macos")] aliases: &case_aliases::DirectoryAliases<'scope>,
        scope: &rayon::Scope<'scope>,
        attributes: Option<(&DirectoryRules, &mut gix_attributes::search::Outcome)>,
        parent_tree: &mut Option<Merge<Tree>>,
    ) -> Result<Option<(PresentDirEntryKind, String)>, SnapshotError> {
        if self.cancelled.is_some_and(|cancel| cancel()) {
            return Err(SnapshotError::Cancelled);
        }
        let (entry, file_name) = entry;
        if self
            .probe_changed
            .is_some_and(|changed| changed.load(AtomicOrdering::Relaxed))
        {
            return Ok(None);
        }
        let file_type = entry.file_type().unwrap();
        let name_string = match file_name.into_string() {
            Ok(name_string) => name_string,
            Err(name) => {
                // A path that isn't valid UTF-8 can't be represented as a
                // RepoPath, so it can never be tracked. Skip it instead of
                // failing the whole snapshot, and let the caller report it.
                self.invalid_utf8_paths_tx.send((dir.to_owned(), name)).ok();
                return Ok(None);
            }
        };

        if RESERVED_DIR_NAMES.contains(&name_string.as_str()) {
            return Ok(None);
        }
        let name = RepoPathComponent::new(&name_string).unwrap();
        let path = dir.join(name);
        let maybe_current_file_state = file_states.get_at(dir, name);
        #[cfg(target_os = "macos")]
        let (name_string, path, maybe_current_file_state) = {
            let alias = if file_type.is_file() && maybe_current_file_state.is_none() {
                aliases.resolve(
                    dir,
                    &self.tree_state.working_copy_path,
                    file_states,
                    &name_string,
                )
            } else {
                None
            };
            if let Some(canonical) = alias {
                let name = RepoPathComponent::new(canonical).unwrap();
                (canonical.to_owned(), dir.join(name), file_states.get_at(dir, name))
            } else {
                (name_string, path, maybe_current_file_state)
            }
        };
        #[cfg(target_os = "macos")]
        let name = RepoPathComponent::new(&name_string).unwrap();
        if name.as_internal_str() == ".gitattributes" && maybe_current_file_state.is_none() {
            self.tracked_attributes
                .store(false, AtomicOrdering::Relaxed);
            if let Some(changed) = self.probe_changed {
                changed.store(true, AtomicOrdering::Relaxed);
            }
        }
        if let Some(file_state) = &maybe_current_file_state
            && file_state.file_type == FileType::GitSubmodule
        {
            if name.as_internal_str() == ".gitattributes"
                && let Some(changed) = self.probe_changed
            {
                changed.store(true, AtomicOrdering::Relaxed);
            }
            return Ok(None);
        }

        if file_type.is_dir() {
            let file_states = file_states.prefixed_at(dir, name);
            // If a submodule was added in commit C, and a user decides to run
            // `kk new <something before C>` from after C, then the submodule
            // files stick around but it is no longer seen as a submodule.
            // We need to ensure that it is not tracked as if it was added to
            // the main repo.
            // See https://github.com/jj-vcs/jj/issues/4349.
            // To solve this, we ignore all nested repos entirely.
            let disk_dir = entry.path();
            if git_ignore.matches_dir(&path)
                && self.force_tracking_matcher.visit(&path).is_nothing()
            {
                if has_nested_repository(&disk_dir) {
                    return Ok(None);
                }
                if let Some(changed) = self.probe_changed
                    && file_states.paths().next().is_some()
                {
                    // Tracked-only traversal cannot see newly added, ignored
                    // attribute files. Let the full scan evaluate their rules.
                    changed.store(true, AtomicOrdering::Relaxed);
                    return Ok(None);
                }
                // If the whole directory is ignored by .gitignore, visit only
                // paths we're already tracking. This is because .gitignore in
                // ignored directory must be ignored. It's also more efficient.
                // start_tracking_matcher is NOT tested here because we need to
                // scan directory entries to report untracked paths.
                self.spawn_ok(scope, move |_| {
                    self.visit_tracked_files(file_states).block_on()
                });
            } else {
                let visit = self.matcher.visit(&path);
                if !visit.is_nothing() {
                    let deletion_candidate = match visit {
                        Visit::Specific {
                            dirs: VisitDirs::Set(dirs),
                            files: VisitFiles::Set(files),
                        } if dirs.is_empty() && files.len() == 1 => files.into_iter().next(),
                        _ => None,
                    };
                    let directory_to_visit = DirectoryToVisit {
                        dir: path,
                        #[cfg(target_os = "macos")]
                        shared,
                        disk_dir,
                        git_ignore: git_ignore.clone(),
                        file_states,
                        deletion_candidate,
                    };
                    self.spawn_ok(scope, |scope| {
                        self.visit_directory(directory_to_visit, scope)
                    });
                }
            }
            // Whether or not the directory path matches, any child file entries
            // shouldn't be touched within the current recursion step.
            Ok(Some((PresentDirEntryKind::Dir, name_string)))
        } else if self.matcher.matches(&path) {
            #[cfg(feature = "git")]
            if self.lfs.is_some() && path.as_ref() == crate::lfs_manifest::path() {
                // The list is generated from the resulting tree after scanning.
                return Ok(None);
            }
            if let Some(progress) = self.progress {
                progress(&path);
            }
            if maybe_current_file_state.is_none()
                && (git_ignore.matches_file(&path) && !self.force_tracking_matcher.matches(&path))
            {
                // If it wasn't already tracked and it matches
                // the ignored paths, then ignore it.
                Ok(None)
            } else if maybe_current_file_state.is_none()
                && !self.start_tracking_matcher.matches(&path)
            {
                // Leave the file untracked
                self.untracked_paths_tx
                    .send((path, UntrackedReason::FileNotAutoTracked))
                    .ok();
                Ok(None)
            } else {
                let metadata = entry_metadata(entry)?;
                if maybe_current_file_state.is_none()
                    && (metadata.len() > self.max_new_file_size
                        && !self.force_tracking_matcher.matches(&path))
                    && !self.has_lfs_conversion()
                {
                    // Leave the large file untracked
                    let reason = UntrackedReason::FileTooLarge {
                        size: metadata.len(),
                        max_size: self.max_new_file_size,
                    };
                    self.untracked_paths_tx.send((path, reason)).ok();
                    Ok(None)
                } else if let Some(new_file_state) = file_state(&metadata)
                    .map_err(|err| snapshot_error_for_mtime_out_of_range(err, &entry.path()))?
                {
                    let values = attributes
                        .map_or_else(PathAttributes::default, |(rules, outcome)| {
                            rules.at_path(&path, outcome)
                        });
                    self.process_present_file(
                        path,
                        &entry.path(),
                        maybe_current_file_state.as_ref(),
                        new_file_state,
                        values,
                        parent_tree,
                    )
                    .await?;
                    Ok(Some((PresentDirEntryKind::File, name_string)))
                } else {
                    // Special file is not considered present
                    Ok(None)
                }
            }
        } else {
            Ok(None)
        }
    }

    /// Visits only paths we're already tracking.
    async fn visit_tracked_files<'a>(
        &self,
        file_states: impl IntoIterator<Item = (&'a RepoPath, FileState)>,
    ) -> Result<(), SnapshotError> {
        let mut parent_tree = None;
        for (tracked_path, current_file_state) in file_states {
            #[cfg(feature = "git")]
            if self.lfs.is_some() && tracked_path == crate::lfs_manifest::path() {
                continue;
            }
            if current_file_state.file_type == FileType::GitSubmodule {
                continue;
            }
            if !self.matcher.matches(tracked_path) {
                continue;
            }
            if let Some(progress) = self.progress {
                progress(tracked_path);
            }
            let disk_path = tracked_path.to_fs_path(&self.tree_state.working_copy_path)?;
            let metadata = match disk_path.symlink_metadata() {
                Ok(metadata) => Some(metadata),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(SnapshotError::Other {
                        message: format!("Failed to stat file {}", disk_path.display()),
                        err: err.into(),
                    });
                }
            };
            if let Some(metadata) = &metadata
                && let Some(new_file_state) = file_state(metadata)
                    .map_err(|err| snapshot_error_for_mtime_out_of_range(err, &disk_path))?
            {
                let attributes = self
                    .attributes
                    .map(|attributes| attributes.at_path(tracked_path))
                    .transpose()
                    .map_err(|err| SnapshotError::Other {
                        message: format!("Failed to read project attributes for {tracked_path:?}"),
                        err: err.into(),
                    })?
                    .unwrap_or_default();
                self.process_present_file(
                    tracked_path.to_owned(),
                    &disk_path,
                    Some(&current_file_state),
                    new_file_state,
                    attributes,
                    &mut parent_tree,
                )
                .await?;
            } else {
                self.deleted_files_tx.send(tracked_path.to_owned()).ok();
            }
        }
        Ok(())
    }

    async fn process_present_file(
        &self,
        path: RepoPathBuf,
        disk_path: &Path,
        maybe_current_file_state: Option<&FileState>,
        mut new_file_state: FileState,
        attributes: PathAttributes,
        parent_tree: &mut Option<Merge<Tree>>,
    ) -> Result<(), SnapshotError> {
        if self.cancelled.is_some_and(|cancel| cancel()) {
            return Err(SnapshotError::Cancelled);
        }
        if let Some(changed) = self.probe_changed {
            let control = path.as_internal_file_string() == ".kklfs"
                || path
                    .split()
                    .is_some_and(|(_, name)| name.as_internal_str() == ".gitattributes");
            if control
                && (!matches!(new_file_state.file_type, FileType::Normal { .. })
                    || !self.probe_control_unchanged(&path, disk_path).await)
            {
                changed.store(true, AtomicOrdering::Relaxed);
            } else {
                self.probe_file_state(&path, maybe_current_file_state, new_file_state);
            }

            return Ok(());
        }
        let mut conversion = SnapshotConversion::default();
        if matches!(new_file_state.file_type, FileType::Normal { .. }) {
            #[cfg(feature = "git")]
            if let Some(lfs) = self.lfs {
                (conversion.is_lfs, conversion.was_recorded_lfs) = lfs.track_file(
                    &path,
                    attributes,
                    new_file_state.size,
                    self.max_new_file_size,
                    maybe_current_file_state.is_none(),
                );
            }
            conversion.eol = self
                .eol
                .map(|rules| rules.policy_for_attributes(attributes));
            new_file_state.conversion_policy = if conversion.is_lfs {
                FileState::LFS_POLICY
            } else if let Some(policy) = conversion.eol {
                policy.cache_key()
            } else {
                self.tree_state.target_eol_strategy.legacy_policy()
            };
        }
        #[cfg(feature = "git")]
        if !matches!(new_file_state.file_type, FileType::Normal { .. }) {
            conversion.was_recorded_lfs = self.lfs.is_some_and(|lfs| lfs.is_recorded(&path));
        }

        let update = self
            .get_updated_tree_value(
                &path,
                disk_path,
                maybe_current_file_state,
                &new_file_state,
                conversion,
                parent_tree,
            )
            .await?;
        #[cfg(feature = "git")]
        if !conversion.is_lfs && conversion.was_recorded_lfs {
            // Restoring a pointer placeholder may have replaced the disk file.
            new_file_state.mtime = MillisSinceEpoch(0);
        }
        // Preserve materialized conflict data for normal, non-resolved files
        if matches!(new_file_state.file_type, FileType::Normal { .. })
            && !update
                .as_ref()
                .is_some_and(|update| update.value.is_resolved())
        {
            new_file_state.materialized_conflict_data =
                maybe_current_file_state.and_then(|state| state.materialized_conflict_data);
        }
        if let Some(update) = update {
            self.tree_entries_tx.send((path.clone(), update)).ok();
        }
        if Some(&new_file_state) != maybe_current_file_state {
            self.file_states_tx.send((path, new_file_state)).ok();
        }
        Ok(())
    }

    async fn probe_control_unchanged(&self, path: &RepoPath, disk: &Path) -> bool {
        let Ok(value) = self.current_tree.path_value(path).await else {
            return false;
        };
        let Some(TreeValue::File { id, .. }) = value.as_normal() else {
            return false;
        };
        let Ok(bytes) = fs::read(disk) else {
            return false;
        };
        let Ok(mut file) = self.store().read_file(path, id).await else {
            return false;
        };
        let mut recorded = Vec::new();
        if file.read_to_end(&mut recorded).await.is_err() {
            return false;
        }
        if path
            .split()
            .is_some_and(|(_, name)| name.as_internal_str() == ".gitattributes")
        {
            crate::repo_attributes::same_rules(&bytes, &recorded)
        } else {
            bytes == recorded
        }
    }

    /// Emits file paths that don't exist in the `present_entries`.
    fn emit_deleted_files(
        &self,
        dir: &RepoPath,
        file_states: FileStates<'_>,
        present_entries: &PresentDirEntries,
    ) {
        let slash = usize::from(!dir.is_root());
        let len = dir.as_internal_file_string().len() + slash;
        let entries = file_states.data;
        let mut start = 0;
        while start < entries.len() {
            // A present directory covers a contiguous range. Find its end
            // without walking every tracked descendant at each ancestor.
            let entry = entries.entry(start);
            let tail = entry.path.get(len..).unwrap_or("");
            let (present, end) = if let Some((name, _)) = tail.split_once('/') {
                let group_len = entries.slice(start..entries.len()).partition_point(|path| {
                    path.get(len..)
                        .and_then(|tail| tail.strip_prefix(name))
                        .is_some_and(|suffix| suffix.starts_with('/'))
                });
                (present_entries.dirs.contains(name), start + group_len)
            } else {
                (present_entries.files.contains(tail), start + 1)
            };
            if !present {
                for entry in entries.slice(start..end).iter() {
                    let path = RepoPath::from_internal_string(entry.path).unwrap();
                    // Submodules are retained even when their files disappear.
                    if !self.matcher.matches(path)
                        || entry.file_state().file_type == FileType::GitSubmodule
                    {
                        continue;
                    }
                    if self.deleted_files_tx.send(path.to_owned()).is_err() {
                        return;
                    }
                }
            }
            start = end;
        }
    }

    async fn get_updated_tree_value(
        &self,
        repo_path: &RepoPath,
        disk_path: &Path,
        maybe_current_file_state: Option<&FileState>,
        new_file_state: &FileState,
        conversion: SnapshotConversion,
        parent_tree: &mut Option<Merge<Tree>>,
    ) -> Result<Option<SnapshotTreeUpdate>, SnapshotError> {
        let clean = match maybe_current_file_state {
            None => {
                // untracked
                false
            }
            Some(current_file_state) => {
                // If the file's mtime was set at the same time as this state file's own mtime,
                // then we don't know if the file was modified before or after this state file.
                let metadata_clean = new_file_state.is_clean(current_file_state);
                if metadata_clean
                    && current_file_state.mtime >= self.tree_state.own_mtime
                    && self
                        .tree_state
                        .next_snapshot_mtime
                        .is_some_and(|boundary| current_file_state.mtime < boundary)
                {
                    // Cache the pre-scan timestamp once these racy entries have
                    // been checked, even if their content and stat data match.
                    self.tree_state
                        .snapshot_boundary_needed
                        .store(true, AtomicOrdering::Relaxed);
                }
                metadata_clean && current_file_state.mtime < self.tree_state.own_mtime
            }
        };
        if clean
            && !self
                .reported_attributes
                .is_some_and(|paths| paths.contains(repo_path))
        {
            Ok(None)
        } else {
            let (dir, name) = repo_path
                .split()
                .expect("a working file has a parent directory");
            // Reuse the immutable directory for neighboring files in this worker.
            // Ignored-directory traversal may pass files from several directories.
            if parent_tree.as_ref().is_none_or(|tree| tree.dir() != dir) {
                *parent_tree = self
                    .current_tree
                    .trees()
                    .await?
                    .sub_tree_recursive(dir)
                    .await?;
            }
            let current_tree_values = parent_tree
                .as_ref()
                .map_or_else(Merge::absent, |tree| tree.value(name).cloned());
            let new_file_type = if !self.tree_state.symlink_support {
                let mut new_file_type = new_file_state.file_type.clone();
                if matches!(new_file_type, FileType::Normal { .. })
                    && matches!(current_tree_values.as_normal(), Some(TreeValue::Symlink(_)))
                {
                    new_file_type = FileType::Symlink;
                }
                new_file_type
            } else {
                new_file_state.file_type.clone()
            };
            let new_tree_values = match new_file_type {
                FileType::Normal { exec_bit } => {
                    self.write_path_to_store(
                        repo_path,
                        disk_path,
                        &current_tree_values,
                        exec_bit,
                        maybe_current_file_state.and_then(|state| state.materialized_conflict_data),
                        conversion,
                    )
                    .await?
                }
                FileType::Symlink => {
                    let id = self.write_symlink_to_store(repo_path, disk_path).await?;
                    Merge::normal(TreeValue::Symlink(id))
                }
                FileType::GitSubmodule => panic!("git submodule cannot be written to store"),
            };
            if new_tree_values != current_tree_values {
                let replaces_file =
                    matches!(
                        current_tree_values.as_normal(),
                        Some(TreeValue::File { .. })
                    ) && matches!(new_tree_values.as_normal(), Some(TreeValue::File { .. }));
                Ok(Some(SnapshotTreeUpdate {
                    value: new_tree_values,
                    replaces_file,
                    #[cfg(feature = "git")]
                    touches_lfs: conversion.is_lfs || conversion.was_recorded_lfs,
                }))
            } else {
                Ok(None)
            }
        }
    }

    fn store(&self) -> &Store {
        &self.tree_state.store
    }

    async fn write_path_to_store(
        &self,
        repo_path: &RepoPath,
        disk_path: &Path,
        current_tree_values: &MergedTreeValue,
        exec_bit: ExecBit,
        materialized_conflict_data: Option<MaterializedConflictData>,
        conversion: SnapshotConversion,
    ) -> Result<MergedTreeValue, SnapshotError> {
        if let Some(current_tree_value) = current_tree_values.as_resolved() {
            let id = self
                .write_file_to_store(repo_path, disk_path, conversion)
                .await?;
            // On Windows, we preserve the executable bit from the current tree.
            let executable = exec_bit.for_tree_value(self.tree_state.exec_policy(), || {
                if let Some(TreeValue::File {
                    id: _,
                    executable,
                    copy_id: _,
                }) = current_tree_value
                {
                    Some(*executable)
                } else {
                    None
                }
            });
            // Preserve the copy id from the current tree
            let copy_id = {
                if let Some(TreeValue::File {
                    id: _,
                    executable: _,
                    copy_id,
                }) = current_tree_value
                {
                    copy_id.clone()
                } else {
                    CopyId::placeholder()
                }
            };
            Ok(Merge::normal(TreeValue::File {
                id,
                executable,
                copy_id,
            }))
        } else if let Some(old_file_ids) = current_tree_values.to_file_id_merge() {
            // Safe to unwrap because the copy id exists exactly on the file variant
            let copy_id_merge = current_tree_values.to_copy_id_merge().unwrap();
            let copy_id = copy_id_merge
                .resolve_trivial(SameChange::Accept)
                .cloned()
                .flatten()
                .unwrap_or_else(CopyId::placeholder);
            let new_file_ids = self
                .snapshot_file_conflict(
                    &old_file_ids,
                    repo_path,
                    disk_path,
                    materialized_conflict_data.map_or(MIN_CONFLICT_MARKER_LEN, |data| {
                        data.conflict_marker_len as usize
                    }),
                    conversion,
                )
                .await?;
            match new_file_ids.into_resolved() {
                Ok(file_id) => {
                    // On Windows, we preserve the executable bit from the merged trees.
                    let executable = exec_bit.for_tree_value(self.tree_state.exec_policy(), || {
                        current_tree_values
                            .to_executable_merge()
                            .as_ref()
                            .and_then(conflicts::resolve_file_executable)
                    });
                    Ok(Merge::normal(TreeValue::File {
                        id: file_id.unwrap(),
                        executable,
                        copy_id,
                    }))
                }
                Err(new_file_ids) => {
                    if new_file_ids != old_file_ids {
                        Ok(current_tree_values.with_new_file_ids(&new_file_ids))
                    } else {
                        Ok(current_tree_values.clone())
                    }
                }
            }
        } else {
            Ok(current_tree_values.clone())
        }
    }

    async fn snapshot_file_conflict(
        &self,
        old_file_ids: &Merge<Option<FileId>>,
        path: &RepoPath,
        disk_path: &Path,
        marker_len: usize,
        conversion: SnapshotConversion,
    ) -> Result<Merge<Option<FileId>>, SnapshotError> {
        let is_lfs = conversion.is_lfs;
        let mut file = File::open(disk_path).map_err(|err| SnapshotError::Other {
            message: format!("Failed to open file {}", disk_path.display()),
            err: err.into(),
        })?;
        if is_lfs {
            let mut prefix = Vec::new();
            std::io::Read::by_ref(&mut file)
                .take(marker_len as u64)
                .read_to_end(&mut prefix)
                .map_err(|err| SnapshotError::Other {
                    message: "Failed to inspect LFS conflict markers".to_owned(),
                    err: err.into(),
                })?;
            if prefix != vec![b'<'; marker_len] {
                return Ok(Merge::normal(
                    self.write_file_to_store(path, disk_path, conversion)
                        .await?,
                ));
            }

            std::io::Seek::rewind(&mut file).map_err(|err| SnapshotError::Other {
                message: "Failed to rewind LFS conflict contents".to_owned(),
                err: err.into(),
            })?;
        }

        let mut reader: Box<dyn AsyncRead + Send + Unpin> = if is_lfs {
            Box::new(AllowStdIo::new(file))
        } else {
            self.clean_file(path, AllowStdIo::new(file), conversion)
                .await
                .map_err(|err| SnapshotError::Other {
                    message: "Failed to convert the EOL".to_owned(),
                    err: err.into(),
                })?
        };
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .await
            .map_err(|err| SnapshotError::Other {
                message: "Failed to read conflicted file contents".to_owned(),
                err: err.into(),
            })?;
        if is_lfs
            && conflicts::parse_conflict(&contents, old_file_ids.simplify().num_sides(), marker_len)
                .is_none()
        {
            return Ok(Merge::normal(
                self.write_file_to_store(path, disk_path, conversion)
                    .await?,
            ));
        }

        Ok(
            conflicts::update_from_content(old_file_ids, self.store(), path, &contents, marker_len)
                .await?,
        )
    }

    async fn write_file_to_store(
        &self,
        path: &RepoPath,
        disk_path: &Path,
        conversion: SnapshotConversion,
    ) -> Result<FileId, SnapshotError> {
        #[cfg_attr(not(feature = "git"), expect(unused_mut))]
        let mut file = File::open(disk_path).map_err(|err| SnapshotError::Other {
            message: format!("Failed to open file {}", disk_path.display()),
            err: err.into(),
        })?;
        #[cfg(feature = "git")]
        if let Some(lfs) = self.lfs
            && conversion.is_lfs
        {
            // Keep the 64 KiB LFS buffer out of recursive Rayon scan frames.
            // Allocate it only when a file actually needs cleaning.
            let pointer = Box::pin(lfs.cache.clean(&mut AllowStdIo::new(file)))
                .await
                .map_err(|err| SnapshotError::Other {
                    message: format!("Failed to capture LFS content at {}", disk_path.display()),
                    err: err.into(),
                })?;
            // Batch only the cleaned bytes. A pointer can be valid even
            // when its payload is absent from the local cache.
            if let Some(batch) = self.blob_batch {
                return Ok(batch.stage_lfs_conversion(pointer.as_slice()).await?);
            }

            return Ok(self
                .store()
                .write_file(path, &mut pointer.as_slice())
                .await?);
        }

        #[cfg(feature = "git")]
        if let Some(lfs) = self.lfs
            && conversion.was_recorded_lfs
        {
            // An explicit non-LFS rule can turn a recorded LFS file back into
            // ordinary contents. Never record the placeholder as those contents.
            let result = (|| -> io::Result<()> {
                let mut prefix = Vec::with_capacity(1024);
                std::io::Read::by_ref(&mut file)
                    .take(1024)
                    .read_to_end(&mut prefix)?;
                if let Some(pointer) = crate::lfs::Pointer::parse(&prefix) {
                    let permissions = file.metadata()?.permissions();
                    let mut payload = lfs.cache.open(&pointer)?.ok_or_else(|| {
                        io::Error::other(
                            "LFS content is unavailable; fetch it before disabling LFS",
                        )
                    })?;
                    let parent = disk_path.parent().expect("working file has a parent");
                    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
                    io::copy(&mut payload, &mut temporary)?;
                    temporary.as_file().set_permissions(permissions)?;
                    temporary.as_file().sync_all()?;
                    if !fs::symlink_metadata(disk_path)?.is_file() || fs::read(disk_path)? != prefix
                    {
                        return Err(io::Error::other(
                            "LFS placeholder changed while snapshotting",
                        ));
                    }
                    temporary.persist(disk_path).map_err(|err| err.error)?;
                    std::io::Seek::rewind(&mut payload)?;
                    file = payload;
                } else {
                    std::io::Seek::rewind(&mut file)?;
                }
                Ok(())
            })();
            result.map_err(|err| SnapshotError::Other {
                message: format!("Failed to restore ordinary contents at {path:?}"),
                err: err.into(),
            })?;
        }

        #[cfg(feature = "git")]
        let contents = if conversion.was_recorded_lfs {
            // The preceding pointer probe leaves the reader rewound. Buffer the
            // body without reusing the bytes read by the probe.
            self.clean_file(
                path,
                AllowStdIo::new(std::io::BufReader::new(file)),
                conversion,
            )
            .await
        } else {
            self.clean_file(path, AllowStdIo::new(file), conversion).await
        };
        #[cfg(not(feature = "git"))]
        let contents = self.clean_file(path, AllowStdIo::new(file), conversion).await;
        let mut contents = contents.map_err(|err| SnapshotError::Other {
            message: "Failed to convert the EOL".to_string(),
            err: err.into(),
        })?;
        #[cfg(feature = "git")]
        if !conversion.is_lfs
            && let Some(batch) = self.blob_batch
            && let Some((_, name)) = path.split()
            && !matches!(name.as_internal_str(), ".gitattributes" | ".gitignore" | ".kklfs")
        {
            if conversion.was_recorded_lfs {
                return Ok(batch.stage_lfs_conversion(contents).await?);
            }
            return Ok(batch.stage(contents).await?);
        }
        Ok(self.store().write_file(path, &mut contents).await?)
    }

    async fn write_symlink_to_store(
        &self,
        path: &RepoPath,
        disk_path: &Path,
    ) -> Result<SymlinkId, SnapshotError> {
        if self.tree_state.symlink_support {
            let target = disk_path.read_link().map_err(|err| SnapshotError::Other {
                message: format!("Failed to read symlink {}", disk_path.display()),
                err: err.into(),
            })?;
            let str_target = symlink_target_convert_to_store(&target).ok_or_else(|| {
                SnapshotError::InvalidUtf8SymlinkTarget {
                    path: disk_path.to_path_buf(),
                }
            })?;
            Ok(self.store().write_symlink(path, &str_target).await?)
        } else {
            let target = fs::read(disk_path).map_err(|err| SnapshotError::Other {
                message: format!("Failed to read file {}", disk_path.display()),
                err: err.into(),
            })?;
            let string_target =
                String::from_utf8(target).map_err(|_| SnapshotError::InvalidUtf8SymlinkTarget {
                    path: disk_path.to_path_buf(),
                })?;
            Ok(self.store().write_symlink(path, &string_target).await?)
        }
    }
}

fn snapshot_error_for_mtime_out_of_range(err: MtimeOutOfRange, path: &Path) -> SnapshotError {
    SnapshotError::Other {
        message: format!("Failed to process file metadata {}", path.display()),
        err: err.into(),
    }
}

/// Functions to update local-disk files from the store.
impl TreeState {
    async fn write_file(
        &self,
        disk_path: &Path,
        contents: impl AsyncRead + Send + Unpin,
        exec_bit: ExecBit,
        apply_eol_conversion: bool,
        created: Option<CreatedFile<'_>>,
    ) -> Result<FileState, CheckoutError> {
        let mut file = open_checkout_file(disk_path, created)?;
        let contents = if apply_eol_conversion {
            self.target_eol_strategy
                .convert_eol_for_update(contents)
                .await
                .map_err(|err| CheckoutError::Other {
                    message: "Failed to convert the EOL for the content".to_string(),
                    err: err.into(),
                })?
        } else {
            Box::new(contents)
        };
        let size = copy_async_to_sync(contents, &mut file)
            .await
            .map_err(|err| CheckoutError::Other {
                message: format!(
                    "Failed to write the content to the file {}",
                    disk_path.display()
                ),
                err: err.into(),
            })?;
        let metadata = checkout_file_metadata(&file, exec_bit)
            .map_err(|err| checkout_error_for_stat_error(err, disk_path))?;
        FileState::for_file(exec_bit, size as u64, &metadata)
            .map_err(|err| checkout_error_for_mtime_out_of_range(err, disk_path))
    }

    fn write_symlink(&self, disk_path: &Path, target: String) -> Result<FileState, CheckoutError> {
        let target = symlink_target_convert_to_disk(&target);

        if cfg!(windows) {
            // On Windows, "/" can't be part of valid file name, and "/" is also not a valid
            // separator for the symlink target. See an example of this issue in
            // https://github.com/jj-vcs/jj/issues/6934.
            //
            // We use debug_assert_* instead of assert_* because we want to avoid panic in
            // release build, and we are sure that we shouldn't create invalid symlinks in
            // tests.
            debug_assert_ne!(
                target.as_os_str().to_str().map(|path| path.contains('/')),
                Some(true),
                r#"Expect the symlink target doesn't contain "/", but got invalid symlink target: {}."#,
                target.display()
            );
        }

        // On Windows, this will create a nonfunctional link for directories,
        // but at the moment we don't have enough information in the tree to
        // determine whether the symlink target is a file or a directory.
        symlink_file(&target, disk_path).map_err(|err| CheckoutError::Other {
            message: format!(
                "Failed to create symlink from {} to {}",
                disk_path.display(),
                target.display()
            ),
            err: err.into(),
        })?;
        let metadata = disk_path
            .symlink_metadata()
            .map_err(|err| checkout_error_for_stat_error(err, disk_path))?;
        FileState::for_symlink(&metadata)
            .map_err(|err| checkout_error_for_mtime_out_of_range(err, disk_path))
    }

    async fn write_conflict(
        &self,
        disk_path: &Path,
        contents: &[u8],
        exec_bit: ExecBit,
        created: Option<CreatedFile<'_>>,
    ) -> Result<FileState, CheckoutError> {
        let contents = self
            .target_eol_strategy
            .convert_eol_for_update(contents)
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to convert the EOL when writing a merge conflict".to_string(),
                err: err.into(),
            })?;
        let mut file = open_checkout_file(disk_path, created)?;
        let size = copy_async_to_sync(contents, &mut file)
            .await
            .map_err(|err| CheckoutError::Other {
                message: format!("Failed to write conflict to file {}", disk_path.display()),
                err: err.into(),
            })? as u64;
        let metadata = checkout_file_metadata(&file, exec_bit)
            .map_err(|err| checkout_error_for_stat_error(err, disk_path))?;
        FileState::for_file(exec_bit, size, &metadata)
            .map_err(|err| checkout_error_for_mtime_out_of_range(err, disk_path))
    }

    /// Updates the files on disk to match `new_tree`.
    pub async fn check_out(
        &mut self,
        new_tree: &MergedTree,
    ) -> Result<CheckoutStats, CheckoutError> {
        Ok(self.check_out_with_coverage(new_tree, false).await?.0)
    }

    /// When requested, also check whether each change preserves an existing
    /// snapshot's coverage. The caller must still validate the source and clock.
    pub async fn check_out_with_coverage(
        &mut self,
        new_tree: &MergedTree,
        preserve_coverage: bool,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let initialize_fingerprint = self.file_states.all().is_empty()
            && self.tree.tree_ids().as_resolved() == Some(self.store.empty_tree_id())
            && self.watchman_clock.is_none()
            && self.sparse_patterns.len() == 1
            && self.sparse_patterns[0].is_root();
        let old_tree = self.tree.clone();
        let (stats, preserves_coverage) = self
            .update(
                &old_tree,
                new_tree,
                self.sparse_matcher().as_ref(),
                preserve_coverage,
            )
            .await?;
        self.set_tree(new_tree).await?;
        if initialize_fingerprint
            && stats.skipped_files == 0
            && let Some(max_new_file_size) = self.configured_max_new_file_size
        {
            // The initial full checkout already recorded every file's policy.
            // Save the matching settings with it instead of dirtying the next snapshot.
            self.conversion_fingerprint =
                Some(self.conversion_settings_fingerprint(max_new_file_size));
        }

        Ok((stats, preserves_coverage))
    }

    pub async fn set_sparse_patterns(
        &mut self,
        sparse_patterns: Vec<RepoPathBuf>,
    ) -> Result<CheckoutStats, CheckoutError> {
        #[cfg(feature = "watchman")]
        {
            self.snapshot_proof = None;
        }
        let tree = self.tree.clone();
        let _progress = self.store.progress().stage("Updating sparse checkout");
        let old_matcher = PrefixMatcher::new(&self.sparse_patterns);
        let new_matcher = PrefixMatcher::new(&sparse_patterns);
        let added_matcher = DifferenceMatcher::new(&new_matcher, &old_matcher);
        let removed_matcher = DifferenceMatcher::new(&old_matcher, &new_matcher);
        let empty_tree = self.store.empty_merged_tree();
        let added_stats = self
            .update(&empty_tree, &tree, &added_matcher, false)
            .await?
            .0;
        let removed_stats = self
            .remove_sparse_paths(&tree, &empty_tree, &removed_matcher)
            .await?;
        self.sparse_patterns = sparse_patterns;
        assert_eq!(added_stats.updated_files, 0);
        assert_eq!(added_stats.removed_files, 0);
        assert_eq!(removed_stats.updated_files, 0);
        assert_eq!(removed_stats.added_files, 0);
        assert_eq!(removed_stats.skipped_files, 0);
        Ok(CheckoutStats {
            updated_files: 0,
            added_files: added_stats.added_files,
            removed_files: removed_stats.removed_files,
            skipped_files: added_stats.skipped_files,
        })
    }

    async fn remove_sparse_paths(
        &mut self,
        tree: &MergedTree,
        empty: &MergedTree,
        matcher: &dyn Matcher,
    ) -> Result<CheckoutStats, CheckoutError> {
        #[cfg(feature = "git")]
        if self.file_states.all().paths().len() >= MIN_PARALLEL_CHECKOUT_FILES
            && self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>().is_some()
            && tree.tree_ids().is_resolved()
            && let Some(groups) = self.sparse_removal_groups(tree, matcher).await?
        {
            let updates = self
                .store
                .progress()
                .start("Updating working copy", "files", None);
            return Ok(self
                .update_groups(tree, empty, matcher, false, groups, &updates)?
                .0);
        }
        Ok(self.update(tree, empty, matcher, false).await?.0)
    }

    #[cfg(feature = "git")]
    fn update_groups(
        &mut self,
        old_tree: &MergedTree,
        new_tree: &MergedTree,
        matcher: &dyn Matcher,
        preserve_coverage: bool,
        groups: Vec<Vec<RepoPathBuf>>,
        updates: &jj_core::progress::Task,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let state = &*self;
        let stop = AtomicBool::new(false);
        let cancelled = &stop;
        let checkout_backend =
            if old_tree.tree_ids().as_resolved() == Some(self.store.empty_tree_id()) {
                self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>()
            } else {
                None
            };
        let results = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for paths in groups {
                let worker = std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        let partition = PrefixMatcher::new(paths);
                        let selection = IntersectionMatcher::new(matcher, partition);
                        let checkout = || {
                            state
                                .update_files(
                                    old_tree,
                                    new_tree,
                                    &selection,
                                    preserve_coverage,
                                    Some(cancelled),
                                    updates,
                                )
                                .block_on()
                        };
                        if let Some(backend) = checkout_backend {
                            backend.with_checkout_blob_reader(checkout)
                        } else {
                            checkout()
                        }
                        .inspect_err(|_| cancelled.store(true, AtomicOrdering::Relaxed))
                    })
                    .map_err(|err| {
                        cancelled.store(true, AtomicOrdering::Relaxed);
                        CheckoutError::Other {
                            message: "Failed to start checkout worker".to_owned(),
                            err: err.into(),
                        }
                    })?;
                workers.push(worker);
            }
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Result<Vec<_>, _>>()
        })?;
        let mut changed = Vec::new();
        let mut deleted = HashSet::new();
        let mut stats = CheckoutStats::default();
        let mut coverage = preserve_coverage;
        for result in results {
            coverage &= result.preserves_coverage;
            stats.updated_files += result.stats.updated_files;
            stats.added_files += result.stats.added_files;
            stats.removed_files += result.stats.removed_files;
            stats.skipped_files += result.stats.skipped_files;
            changed.extend(result.changed);
            deleted.extend(result.deleted);
        }
        changed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.file_states.merge_in(changed, &deleted);
        Ok((stats, coverage))
    }

    #[cfg(feature = "git")]
    async fn sparse_removal_groups(
        &self,
        tree: &MergedTree,
        matcher: &dyn Matcher,
    ) -> Result<Option<Vec<Vec<RepoPathBuf>>>, CheckoutError> {
        let count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        if count < 2 || matcher.visit(RepoPath::root()).is_nothing() {
            return Ok(None);
        }
        let roots = tree.trees().await?;
        let root = roots.as_resolved().expect("resolved tree");
        let mut groups = vec![(0, Vec::new()); count];
        let mut selected = 0;
        for entry in root.data().entries() {
            let path = RepoPath::root().join(entry.name());
            let directory = matches!(entry.value(), TreeValue::Tree(_));
            let length = if directory {
                let visit = matcher.visit(&path);
                if visit.is_nothing() {
                    continue;
                }
                let states = self.file_states.all().prefixed(&path);
                if matches!(visit, jj_core::matchers::Visit::AllRecursively) {
                    states.paths().len()
                } else {
                    states.paths().filter(|leaf| matcher.matches(leaf)).count()
                }
            } else if matcher.matches(&path) {
                1
            } else {
                continue;
            };
            selected += length;
            let group = if directory {
                groups.iter_mut().min_by_key(|(weight, _)| *weight).unwrap()
            } else {
                &mut groups[0]
            };
            group.0 += length;
            group.1.push(path);
        }
        groups.retain(|(_, paths)| !paths.is_empty());
        if selected < MIN_PARALLEL_CHECKOUT_FILES || groups.len() < 2 {
            return Ok(None);
        }
        let mut identities = HashSet::new();
        for path in groups.iter().flat_map(|(_, paths)| paths) {
            // Different Git names may refer to the same on-disk directory.
            // Keep the normal ordered update for missing or aliased root entries.
            let disk_path = path.to_fs_path(self.working_copy_path())?;
            let Ok(identity) = FileIdentity::from_symlink_path(disk_path) else {
                return Ok(None);
            };
            if !identities.insert(identity) {
                return Ok(None);
            }
        }
        Ok(Some(groups.into_iter().map(|(_, paths)| paths).collect()))
    }

    #[cfg(all(unix, feature = "git"))]
    async fn addition_groups(
        &self,
        tree: &MergedTree,
        matcher: &dyn Matcher,
    ) -> Result<Option<(Vec<Vec<RepoPathBuf>>, CheckoutDirectories)>, CheckoutError> {
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        if workers < 2 || matcher.visit(RepoPath::root()).is_nothing() {
            return Ok(None);
        }
        let roots = tree.trees().await?;
        let root = roots.as_resolved().expect("resolved addition tree");
        if root.data().entries().take(2).count() < 2 {
            return Ok(None);
        }

        // Count actual additions so sparse-excluded directories stay absent.
        let mut directories = BTreeMap::new();
        let mut root_files = Vec::new();
        let mut total = 0;
        let mut entries = root.entries_matching(matcher);
        while let Some((path, value)) = entries.next().await {
            if !matches!(value?, TreeValue::File { .. }) {
                return Ok(None);
            }
            let mut parts = path.components();
            let first = parts.next().expect("tree entry has a name");
            if parts.next().is_none() {
                root_files.push(path);
            } else if let Some(count) = directories.get_mut(first) {
                *count += 1;
            } else {
                directories.insert(first.to_owned(), 1usize);
            }
            total += 1;
        }
        if total < MIN_PARALLEL_CHECKOUT_FILES || directories.len() < 2 {
            return Ok(None);
        }

        let directory_count = directories.len();
        // Equal file counts let adjacent directories share a worker without
        // changing how many files each worker is assigned.
        let use_contiguous_groups = root_files.is_empty()
            && directory_count >= workers
            && directories.values().all_equal();
        let mut contiguous_workers = (0..workers).flat_map(|index| {
            let quota = directory_count / workers + usize::from(index < directory_count % workers);
            iter::repeat_n(index, quota)
        });
        let mut created = CheckoutDirectories::default();
        let mut identities = HashSet::new();
        let mut groups = vec![(0, Vec::new()); workers];
        for (name, files) in directories {
            let path = RepoPath::root().join(&name);
            let disk = path.to_fs_path(self.working_copy_path())?;
            let new = match fs::create_dir(&disk) {
                Ok(()) => true,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
                Err(_) => return Ok(None),
            };
            let id = FileIdentity::from_symlink_path(&disk)
                .and_then(|identity| identity.persistent_id())
                .map_err(|err| checkout_error_for_stat_error(err, &disk))?;
            if new {
                created.0.push((disk.clone(), id));
            }
            if !disk.symlink_metadata().is_ok_and(|m| m.is_dir())
                || reject_reserved_existing_path(&disk).is_err()
                || !identities.insert(id)
            {
                return Ok(None);
            }
            let group = if use_contiguous_groups {
                &mut groups[contiguous_workers.next().expect("one worker per directory")]
            } else {
                groups.iter_mut().min_by_key(|(weight, _)| *weight).unwrap()
            };
            group.0 += files;
            group.1.push(path);
        }
        // All root files use the same ordered worker. If a root file name is
        // an alias for a scheduled directory, defer to the serial checkout.
        for path in &root_files {
            let disk = path.to_fs_path(self.working_copy_path())?;
            match FileIdentity::from_symlink_path(disk).and_then(|id| id.persistent_id()) {
                Ok(id) if identities.contains(&id) => return Ok(None),
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Ok(None),
                _ => {}
            }
        }
        groups.iter_mut().min_by_key(|(weight, _)| *weight).unwrap().1.extend(root_files);
        let groups = groups
            .into_iter()
            .filter(|(_, paths)| !paths.is_empty())
            .map(|(_, paths)| paths)
            .collect();
        Ok(Some((groups, created)))
    }

    async fn update(
        &mut self,
        old_tree: &MergedTree,
        new_tree: &MergedTree,
        matcher: &dyn Matcher,
        preserves_coverage: bool,
    ) -> Result<(CheckoutStats, bool), CheckoutError> {
        let updates = self
            .store
            .progress()
            .start("Updating working copy", "files", None);
        #[cfg(all(unix, feature = "git"))]
        if old_tree.tree_ids().as_resolved() == Some(self.store.empty_tree_id())
            && new_tree.tree_ids().is_resolved()
            && self.store.backend_impl::<jj_git_backend::git_backend::GitBackend>().is_some()
            && let Some((groups, mut directories)) = self.addition_groups(new_tree, matcher).await?
        {
            let result = self.update_groups(
                old_tree,
                new_tree,
                matcher,
                preserves_coverage,
                groups,
                &updates,
            );
            if result.is_ok() {
                directories.0.clear();
            }
            return result;
        }
        let changes = self
            .update_files(
                old_tree,
                new_tree,
                matcher,
                preserves_coverage,
                None,
                &updates,
            )
            .await?;
        let mut stats = changes.stats;
        let coverage = changes.preserves_coverage;
        #[cfg_attr(not(target_os = "macos"), expect(unused_mut))]
        let mut restore = changes.blocked_additions;
        let blocked_count = restore.len() as u32;
        #[cfg(target_os = "macos")]
        restore.extend(case_aliases::missing_retained_files(
            &changes.deleted,
            self.working_copy_path(),
            self.file_states.all(),
        ));
        // Restore from the target after all old names have been unlinked. The
        // ordinary addition path still protects files created by another writer.
        let retry = if !changes.deleted.is_empty() && !restore.is_empty() {
            let selection = FilesMatcher::new(restore);
            let retry_progress =
                self.store
                    .progress()
                    .start("Retrying blocked paths", "files", None);
            let retry = self
                .update_files(
                    &self.store.empty_merged_tree(),
                    new_tree,
                    &selection,
                    false,
                    None,
                    &retry_progress,
                )
                .await?;
            stats.skipped_files = stats.skipped_files - blocked_count + retry.stats.skipped_files;
            Some(retry)
        } else {
            None
        };
        self.file_states.merge_in(changes.changed, &changes.deleted);
        if let Some(retry) = retry {
            self.file_states.merge_in(retry.changed, &retry.deleted);
            return Ok((stats, false));
        }
        Ok((stats, coverage))
    }

    async fn update_files(
        &self,
        old_tree: &MergedTree,
        new_tree: &MergedTree,
        matcher: &dyn Matcher,
        mut preserves_coverage: bool,
        cancelled: Option<&AtomicBool>,
        updates: &jj_core::progress::Task,
    ) -> Result<CheckoutChanges, CheckoutError> {
        // TODO: maybe it's better not include the skipped counts in the "intended"
        // counts
        let mut stats = CheckoutStats {
            updated_files: 0,
            added_files: 0,
            removed_files: 0,
            skipped_files: 0,
        };
        let mut changed_file_states = Vec::new();
        let mut deleted_files = HashSet::new();
        let mut blocked_additions = Vec::new();
        let mut prev_created_path: RepoPathBuf = RepoPathBuf::root();
        let mut directory_cleanup = DirectoryCleanup::default();

        let attributes = Arc::new(
            RepositoryAttributes::load(
                &self.working_copy_path,
                new_tree,
                AttributeSource::Revision,
                &EverythingMatcher,
            )
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to read project attributes".to_owned(),
                err: err.into(),
            })?,
        );
        #[cfg(feature = "git")]
        let lfs = crate::lfs::WorkingCopyConversion::with_attributes(
            &self.store,
            new_tree,
            attributes.clone(),
        )
        .await
        .map_err(|err| CheckoutError::Other {
            message: "Failed to read LFS checkout policies".to_owned(),
            err: err.into(),
        })?;
        let eol = self.target_eol_strategy.rules_with_attributes(attributes);

        let mut process_diff_entry = async |path: RepoPathBuf,
                                            before: MergedTreeValue,
                                            after: MaterializedTreeValue,
                                            lfs_match: Option<bool>|
               -> Result<(), CheckoutError> {
            let apply_eol_conversion = !lfs_match.unwrap_or(false);
            if after.is_absent() {
                stats.removed_files += 1;
            } else if before.is_absent() {
                stats.added_files += 1;
            } else {
                stats.updated_files += 1;
            }

            // Existing Git submodule can be a non-empty directory on disk. We
            // shouldn't attempt to manage it as a tracked path.
            //
            // TODO: It might be better to add general support for paths not
            // tracked by kk than processing submodules specially. For example,
            // paths excluded by .gitignore can be marked as such so that
            // newly-"unignored" paths won't be snapshotted automatically.
            if matches!(before.as_normal(), Some(TreeValue::GitSubmodule(_)))
                && matches!(after, MaterializedTreeValue::GitSubmodule(_))
            {
                tracing::debug!(?path, "Preserving submodule contents until explicit update");
                // Not updating the file state as if there were no diffs. Leave
                // the state type as FileType::GitSubmodule if it was before.
                return Ok(());
            }

            if directory_cleanup.finish_before(path.parent().expect("diff path has no parent")) {
                // Cleanup may have removed a cached ancestor before a directory
                // becomes a file or processing moves to another parent.
                prev_created_path = RepoPathBuf::root();
            }

            // This path and the previous one we did work for may have a common prefix. We
            // can adjust the "working copy" path to the parent directory which we know
            // is already created. If there is no common prefix, this will by default use
            // RepoPath::root() as the common prefix.
            let (common_prefix, adjusted_diff_file_path) =
                path.split_common_prefix(&prev_created_path);

            let disk_path = if adjusted_diff_file_path.is_root() {
                // The path being "root" here implies that the entire path has already been
                // created.
                //
                // e.g we may have have already processed a path like: "foo/bar/baz" and this is
                // our `prev_created_path`.
                //
                // and the current path is:
                // "foo/bar"
                //
                // This results in a common prefix of "foo/bar" with empty string for the
                // remainder since its entire prefix has already been created.
                // This means that we _dont_ need to create its parent dirs
                // either.

                path.to_fs_path(self.working_copy_path())?
            } else {
                let adjusted_working_copy_path =
                    common_prefix.to_fs_path(self.working_copy_path())?;

                // Create parent directories no matter if after.is_present(). This
                // ensures that the path never traverses symlinks.
                let Some(disk_path) =
                    create_parent_dirs(&adjusted_working_copy_path, adjusted_diff_file_path)?
                else {
                    changed_file_states.push((path, FileState::placeholder()));
                    stats.skipped_files += 1;
                    return Ok(());
                };

                // Cache this path for the next iteration. This must occur after
                // `create_parent_dirs` to ensure that the path is only set when
                // no symlinks are encountered. Otherwise there could be
                // opportunity for a filesystem write-what-where attack.
                prev_created_path = path
                    .parent()
                    .map(RepoPath::to_owned)
                    .expect("diff path has no parent");

                disk_path
            };

            #[cfg_attr(not(feature = "git"), expect(unused_mut))]
            let mut after = after;
            #[cfg(feature = "git")]
            if !apply_eol_conversion
                && let Some(conversion) = &lfs
                && let MaterializedTreeValue::File(file) = &mut after
            {
                if let Some(retained) = lfs_checkout::retain_materialization(
                    &self.store,
                    &conversion.cache,
                    &before,
                    file,
                    &disk_path,
                )? {
                    let previous_exec = self.file_states().get_exec_bit(&path);
                    let exec_bit =
                        ExecBit::new_from_repo(file.executable, self.exec_policy(), || {
                            previous_exec
                        });
                    #[cfg(unix)]
                    if ExecBit::new_from_disk(&retained) != exec_bit {
                        let existing = lfs_checkout::open_working_file(&disk_path)
                            .map_err(|err| checkout_error_for_stat_error(err, &disk_path))?;
                        reject_reserved_existing_file(&existing, &disk_path)?;
                        existing
                            .set_permissions(executable_permissions(exec_bit))
                            .map_err(|err| checkout_error_for_stat_error(err, &disk_path))?;
                    }

                    let mut state = FileState::for_file(exec_bit, retained.len(), &retained)
                        .map_err(|err| checkout_error_for_mtime_out_of_range(err, &disk_path))?;
                    state.conversion_policy = FileState::LFS_POLICY;
                    changed_file_states.push((path, state));
                    return Ok(());
                }
            }

            // If the path was present, check reserved path first and delete it.
            let present_file_deleted = before.is_present()
                && if matches!(before.as_normal(), Some(TreeValue::GitSubmodule(_))) {
                    remove_old_submodule_dir(&disk_path)?
                } else {
                    remove_old_file(&disk_path)?
                };

            // Keep a checked new file available for regular-file writes.
            let mut created_file = if present_file_deleted {
                None
            } else {
                prepare_new_file(&disk_path)?
            };
            if !present_file_deleted && created_file.is_none() {
                if matches!(after, MaterializedTreeValue::GitSubmodule(_)) && disk_path.is_dir() {
                    // Failing to materialize submodule, over a directory which
                    // is presumably the submodule before it was added in a
                    // commit, is not an error.
                    // Falling through to the "after" state code, to set the
                    // correct file state.
                } else if matches!(before.as_normal(), Some(TreeValue::GitSubmodule(_)))
                    && after.is_absent()
                {
                    // Failing to delete un-tracked submodule directory is not
                    // an error, as the, possibly untracked, contents would
                    // otherwise be lost.
                    // Falling through to the "after" state code in case there
                    // are parents to be deleted.
                } else {
                    if before.is_absent() && matches!(after, MaterializedTreeValue::File(_)) {
                        blocked_additions.push(path.clone());
                    }
                    changed_file_states.push((path, FileState::placeholder()));
                    stats.skipped_files += 1;
                    return Ok(());
                }
            }

            let writes_file = match &after {
                MaterializedTreeValue::File(_)
                | MaterializedTreeValue::FileConflict(_)
                | MaterializedTreeValue::OtherConflict { .. } => true,
                MaterializedTreeValue::Symlink { .. } => !self.symlink_support,
                _ => false,
            };
            if !writes_file && let Some(created) = created_file.take() {
                created.remove()?;
            }

            // We get the previous executable bit from the file states and not
            // the tree value because only the file states store the on-disk
            // executable bit.
            let get_prev_exec = || self.file_states().get_exec_bit(&path);

            // TODO: Check that the file has not changed before overwriting/removing it.
            let mut file_state = match after {
                MaterializedTreeValue::Absent | MaterializedTreeValue::AccessDenied(_) => {
                    // Keep this verified parent available for adjacent entries.
                    // Remove empty parents when leaving it or finishing the update.
                    directory_cleanup.defer(
                        path.parent().expect("diff path has no parent"),
                        disk_path.parent().unwrap(),
                    );
                    deleted_files.insert(path);
                    return Ok(());
                }
                MaterializedTreeValue::File(file) => {
                    let mut file = file;
                    if apply_eol_conversion && let Some(rules) = &eol {
                        let policy = rules.policy(&path).map_err(|err| CheckoutError::Other {
                            message: format!("Failed to read EOL rules for {path:?}"),
                            err: err.into(),
                        })?;
                        file.reader =
                            Box::pin(policy.smudge(file.reader).await.map_err(|err| {
                                CheckoutError::Other {
                                    message: format!("Failed to convert EOL at {path:?}"),
                                    err: err.into(),
                                }
                            })?);
                    }
                    let exec_bit =
                        ExecBit::new_from_repo(file.executable, self.exec_policy(), get_prev_exec);
                    self.write_file(
                        &disk_path,
                        file.reader,
                        exec_bit,
                        apply_eol_conversion,
                        created_file,
                    )
                    .await?
                }
                MaterializedTreeValue::Symlink { id: _, target } => {
                    if self.symlink_support {
                        self.write_symlink(&disk_path, target)?
                    } else {
                        // The fake symlink file shouldn't be executable.
                        self.write_file(
                            &disk_path,
                            target.as_bytes(),
                            ExecBit(false),
                            false,
                            created_file,
                        )
                        .await?
                    }
                }
                MaterializedTreeValue::GitSubmodule(_) => {
                    tracing::debug!(?path, "Leaving submodule contents for explicit update");
                    // Git behavior: Create the submodule directory but don't
                    // populate/overwrite the contents.
                    match fs::create_dir(&disk_path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(err) => eprintln!(
                            "warning: failed to create submodule directory {path:?}: {err}"
                        ),
                    }
                    FileState::for_gitsubmodule()
                }
                MaterializedTreeValue::Tree(_) => {
                    panic!("unexpected tree entry in diff at {path:?}");
                }
                MaterializedTreeValue::FileConflict(file) => {
                    let conflict_marker_len =
                        choose_materialized_conflict_marker_len(&file.contents);
                    let options = ConflictMaterializeOptions {
                        marker_style: self.conflict_marker_style,
                        marker_len: Some(conflict_marker_len),
                        merge: self.store.merge_options().clone(),
                    };
                    let exec_bit = ExecBit::new_from_repo(
                        file.executable.unwrap_or(false),
                        self.exec_policy(),
                        get_prev_exec,
                    );
                    let contents =
                        materialize_merge_result_to_bytes(&file.contents, &file.labels, &options);
                    let is_lfs = false;
                    #[cfg(feature = "git")]
                    let is_lfs = match &lfs {
                        Some(conversion) => {
                            conversion
                                .matches(&path)
                                .map_err(|err| CheckoutError::Other {
                                    message: format!("Failed to read LFS attributes for {path:?}"),
                                    err: err.into(),
                                })?
                        }
                        None => is_lfs,
                    };
                    let contents = if let Some(rules) = &eol
                        && !is_lfs
                    {
                        let policy = rules.policy(&path).map_err(|err| CheckoutError::Other {
                            message: format!("Failed to read EOL rules for {path:?}"),
                            err: err.into(),
                        })?;
                        let mut converted = Vec::new();
                        policy
                            .smudge(contents.as_slice())
                            .await
                            .map_err(|err| CheckoutError::Other {
                                message: format!("Failed to convert conflict EOL at {path:?}"),
                                err: err.into(),
                            })?
                            .read_to_end(&mut converted)
                            .await
                            .map_err(|err| CheckoutError::Other {
                                message: "Failed to read converted conflict".to_owned(),
                                err: err.into(),
                            })?;
                        bstr::BString::from(converted)
                    } else {
                        contents
                    };
                    let mut file_state = self
                        .write_conflict(&disk_path, &contents, exec_bit, created_file)
                        .await?;
                    file_state.materialized_conflict_data = Some(MaterializedConflictData {
                        conflict_marker_len: conflict_marker_len.try_into().unwrap_or(u32::MAX),
                    });
                    file_state
                }
                MaterializedTreeValue::OtherConflict { id, labels } => {
                    // Unless all terms are regular files, we can't do much
                    // better than trying to describe the merge.
                    let contents = id.describe(&labels);
                    // Since this is a dummy file, it shouldn't be executable.
                    self.write_conflict(
                        &disk_path,
                        contents.as_bytes(),
                        ExecBit(false),
                        created_file,
                    )
                    .await?
                }
            };
            file_state.conversion_policy = if let Some(rules) = &eol {
                rules
                    .policy(&path)
                    .map_err(|err| CheckoutError::Other {
                        message: format!("Failed to read EOL rules for {path:?}"),
                        err: err.into(),
                    })?
                    .cache_key()
            } else {
                self.target_eol_strategy.legacy_policy()
            };
            #[cfg(feature = "git")]
            if let Some(conversion) = &lfs
                && match lfs_match {
                    Some(matched) => matched,
                    None => conversion
                        .matches(&path)
                        .map_err(|err| CheckoutError::Other {
                            message: format!("Failed to read LFS attributes for {path:?}"),
                            err: err.into(),
                        })?,
                }
            {
                file_state.conversion_policy = FileState::LFS_POLICY;
            }
            changed_file_states.push((path, file_state));
            Ok(())
        };

        let mut diff_stream = old_tree
            .diff_for_file_system(new_tree, matcher)
            .map(async |TreeDiffEntry { path, values }| match values {
                Ok(diff) => {
                    let result =
                        materialize_tree_value(&self.store, &path, diff.after, new_tree.labels())
                            .await;
                    let result = result.map(|value| (diff.before, value));
                    (path, result)
                }
                Err(err) => (path, Err(err)),
            })
            .buffered(self.store.concurrency());

        // If a conflicted file didn't change between the two trees, but the conflict
        // labels did, we still need to re-materialize it in the working copy. We don't
        // need to do this if the conflicts have different numbers of sides though since
        // these conflicts are considered different, so they will be materialized by
        // `MergedTree::diff_for_file_system` already.
        let mut conflicts_to_rematerialize: HashMap<RepoPathBuf, MergedTreeValue> =
            if old_tree.tree_ids().num_sides() == new_tree.tree_ids().num_sides()
                && old_tree.labels() != new_tree.labels()
            {
                // TODO: it might be better to merge this stream with the other diff stream,
                // but it could be difficult since the diff stream is not sorted in the same
                // order as the conflicts stream.
                new_tree
                    .conflicts_matching(matcher)
                    .map(|(path, value)| value.map(|value| (path, value)))
                    .try_collect()
                    .await?
            } else {
                HashMap::new()
            };

        while let Some((path, data)) = diff_stream.next().await {
            if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Relaxed)) {
                break;
            }
            let (before, after) = data?;
            #[cfg(not(feature = "git"))]
            let lfs_match = None;
            #[cfg(feature = "git")]
            let lfs_match = if let Some(conversion) = &lfs
                && matches!(&after, MaterializedTreeValue::File(_))
            {
                Some(
                    conversion
                        .matches(&path)
                        .map_err(|err| CheckoutError::Other {
                            message: format!("Failed to read LFS attributes for {path:?}"),
                            err: err.into(),
                        })?,
                )
            } else {
                None
            };
            conflicts_to_rematerialize.remove(&path);
            if preserves_coverage {
                preserves_coverage = checkout_preserves_coverage(
                    &path,
                    &before,
                    &after,
                    self.file_states.all().get(&path).as_ref(),
                    lfs_match,
                );
            }

            process_diff_entry(path, before, after, lfs_match).await?;
            updates.advance(1);
        }

        if !conflicts_to_rematerialize.is_empty() {
            preserves_coverage = false;
            for (path, conflict) in conflicts_to_rematerialize {
                let materialized =
                    materialize_tree_value(&self.store, &path, conflict.clone(), new_tree.labels())
                        .await?;
                process_diff_entry(path, conflict, materialized, None).await?;
                updates.advance(1);
            }

            // We need to re-sort the changed file states since we may have inserted a
            // conflicted file out of order.
            changed_file_states.sort_unstable_by(|(path1, _), (path2, _)| path1.cmp(path2));
        }

        preserves_coverage &= stats.skipped_files == 0;
        Ok(CheckoutChanges {
            blocked_additions,
            stats,
            preserves_coverage,
            changed: changed_file_states,
            deleted: deleted_files,
        })
    }

    /// Sets the current tree to `new_tree` without touching the files on
    /// disk.
    ///
    /// Changed files get a zero mtime so they will be rechecked on the next
    /// snapshot.
    pub async fn reset(&mut self, new_tree: &MergedTree) -> Result<(), ResetError> {
        #[cfg(feature = "git")]
        {
            self.pending_lfs_checkout = None;
        }
        let matcher = self.sparse_matcher();
        let mut changed_file_states = Vec::new();
        let mut deleted_files = HashSet::new();
        let mut diff_stream = self.tree.diff_for_file_system(new_tree, matcher.as_ref());
        while let Some(TreeDiffEntry { path, values }) = diff_stream.next().await {
            let after = values?.after;
            if after.is_absent() {
                deleted_files.insert(path);
            } else {
                let file_type = match after.into_resolved() {
                    Ok(value) => match value.unwrap() {
                        TreeValue::File {
                            id: _,
                            executable,
                            copy_id: _,
                        } => {
                            let get_prev_exec = || self.file_states().get_exec_bit(&path);
                            let exec_bit = ExecBit::new_from_repo(
                                executable,
                                self.exec_policy(),
                                get_prev_exec,
                            );
                            FileType::Normal { exec_bit }
                        }
                        TreeValue::Symlink(_id) => FileType::Symlink,
                        TreeValue::GitSubmodule(_id) => {
                            tracing::debug!(?path, "Preserving submodule contents");
                            FileType::GitSubmodule
                        }
                        TreeValue::Tree(_id) => {
                            panic!("unexpected tree entry in diff at {path:?}");
                        }
                    },
                    Err(_values) => {
                        // TODO: Try to set the executable bit based on the conflict
                        FileType::Normal {
                            exec_bit: ExecBit(false),
                        }
                    }
                };
                let file_state = FileState {
                    file_type,
                    mtime: MillisSinceEpoch(0),
                    size: 0,
                    materialized_conflict_data: None,
                    conversion_policy: 0,
                };
                changed_file_states.push((path, file_state));
            }
        }
        self.file_states
            .merge_in(changed_file_states, &deleted_files);
        self.set_tree(new_tree).await?;
        Ok(())
    }

    /// Like [`Self::reset()`], but discards all recorded file states first so
    /// that all files will be rechecked on the next snapshot.
    pub async fn recover(&mut self, new_tree: &MergedTree) -> Result<(), ResetError> {
        self.file_states.clear();
        self.conversion_fingerprint = None;
        self.reset_watchman();
        self.tree = self.store.empty_merged_tree();
        self.reset(new_tree).await
    }
}

fn checkout_error_for_stat_error(err: io::Error, path: &Path) -> CheckoutError {
    CheckoutError::Other {
        message: format!("Failed to stat file {}", path.display()),
        err: err.into(),
    }
}

fn checkout_error_for_mtime_out_of_range(err: MtimeOutOfRange, path: &Path) -> CheckoutError {
    CheckoutError::Other {
        message: format!("Failed to process file metadata {}", path.display()),
        err: err.into(),
    }
}

/// Working copy state stored in "checkout" file.
#[derive(Clone, Debug)]
struct CheckoutState {
    operation_id: OperationId,
    workspace_name: WorkspaceNameBuf,
}

impl CheckoutState {
    fn load_managed(scope: &MetadataScope) -> Result<Self, WorkingCopyStateError> {
        let read = || -> Result<Self, Box<dyn Error + Send + Sync>> {
            let bytes = scope.record("checkout", b"")?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "Missing owner checkout state")
            })?;
            let proto = crate::protos::local_working_copy::Checkout::decode(bytes.as_slice())?;
            if proto.operation_id.len() != 64 || proto.workspace_name.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid owner checkout state",
                )
                .into());
            }
            Ok(Self {
                operation_id: OperationId::new(proto.operation_id),
                workspace_name: proto.workspace_name.into(),
            })
        };
        read().map_err(|err| WorkingCopyStateError {
            message: "Failed to read owner checkout state".to_owned(),
            err,
        })
    }

    fn save_managed(&self, scope: &MetadataScope) -> Result<(), WorkingCopyStateError> {
        let proto = crate::protos::local_working_copy::Checkout {
            operation_id: self.operation_id.to_bytes(),
            workspace_name: (*self.workspace_name).into(),
        };
        scope
            .set_record("checkout", b"", Some(proto.encode_to_vec()))
            .map_err(|err| WorkingCopyStateError {
                message: "Failed to prepare owner checkout state".to_owned(),
                err: err.into(),
            })
    }

    fn load(state_path: &Path) -> Result<Self, WorkingCopyStateError> {
        let wrap_err = |err| WorkingCopyStateError {
            message: "Failed to read checkout state".to_owned(),
            err,
        };
        let buf = fs::read(state_path.join("checkout")).map_err(|err| wrap_err(err.into()))?;
        let proto = crate::protos::local_working_copy::Checkout::decode(&*buf)
            .map_err(|err| wrap_err(err.into()))?;
        Ok(Self {
            operation_id: OperationId::new(proto.operation_id),
            workspace_name: if proto.workspace_name.is_empty() {
                // For compatibility with old working copies.
                // TODO: Delete in mid 2022 or so
                WorkspaceName::DEFAULT.to_owned()
            } else {
                proto.workspace_name.into()
            },
        })
    }

    #[instrument(skip_all)]
    fn save(&self, state_path: &Path) -> Result<(), WorkingCopyStateError> {
        let wrap_err = |err| WorkingCopyStateError {
            message: "Failed to write checkout state".to_owned(),
            err,
        };
        let proto = crate::protos::local_working_copy::Checkout {
            operation_id: self.operation_id.to_bytes(),
            workspace_name: (*self.workspace_name).into(),
        };
        let mut temp_file = new_temp_file_with_default_permissions(state_path)
            .map_err(|err| wrap_err(err.into()))?;
        temp_file
            .as_file_mut()
            .write_all(&proto.encode_to_vec())
            .map_err(|err| wrap_err(err.into()))?;
        // TODO: Retry if persisting fails (it will on Windows if the file happened to
        // be open for read).
        persist_temp_file(temp_file, state_path.join("checkout"))
            .map_err(|err| wrap_err(err.into()))?;
        Ok(())
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct SparseTreeState {
    #[prost(message, optional, tag = "3")]
    sparse_patterns: Option<crate::protos::local_working_copy::SparsePatterns>,
}

/// Working copy stored as files on the local filesystem.
pub struct LocalWorkingCopy {
    store: Arc<Store>,
    working_copy_path: PathBuf,
    state_path: PathBuf,
    checkout_state: CheckoutState,
    owner_metadata: Option<MetadataScope>,
    tree_state: OnceCell<TreeState>,
    #[cfg(feature = "watchman")]
    tree_metadata: OnceCell<snapshot_preflight::TreeMetadata>,
    sparse_patterns: OnceCell<Vec<RepoPathBuf>>,
    tree_state_settings: TreeStateSettings,
    #[cfg(feature = "watchman")]
    prepared_watchman_query: Arc<std::sync::Mutex<Option<PreparedWatchmanQuery>>>,
}

#[cfg(feature = "watchman")]
struct PreparedWatchmanQuery {
    sources: Vec<Option<file_state_cache::Signature>>,
    previous_clock: Option<crate::protos::local_working_copy::WatchmanClock>,
    config: WatchmanConfig,
    shared: bool,
    result: Result<(watchman::Clock, Option<Vec<PathBuf>>), TreeStateError>,
}

#[cfg(feature = "watchman")]
impl PreparedWatchmanQuery {
    fn prepare_shared(
        directory: &Path,
        scope: Option<&MetadataScope>,
        previous_clock: Option<crate::protos::local_working_copy::WatchmanClock>,
        config: WatchmanConfig,
        mut result: (watchman::Clock, Option<Vec<PathBuf>>),
    ) -> Self {
        let sources = watchman_query_sources(directory, scope);
        if sources.is_none() {
            result.1 = None;
        }
        Self {
            sources: sources.unwrap_or_default(),
            previous_clock,
            config,
            shared: true,
            result: Ok(result),
        }
    }
}

#[cfg(feature = "watchman")]
fn watchman_query_sources(
    directory: &Path,
    scope: Option<&MetadataScope>,
) -> Option<Vec<Option<file_state_cache::Signature>>> {
    if let Some(scope) = scope {
        return Some(vec![Some(state_db::managed_source(scope)?)]);
    }
    [
        "tree_state",
        "tree_state-journal",
        "tree_state.delta",
        "tree_state.cache",
        "tree_state.sparse",
    ]
    .map(|name| match fs::metadata(directory.join(name)) {
        Ok(metadata) if metadata.is_file() => {
            if name == "tree_state" {
                file_state_cache::source_signature(&directory.join(name)).map(Some)
            } else {
                file_state_cache::signature(&metadata).map(Some)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(None),
        _ => None,
    })
    .into_iter()
    .collect()
}

#[async_trait(?Send)]
impl WorkingCopy for LocalWorkingCopy {
    fn name(&self) -> &str {
        if self.owner_metadata.is_some() {
            Self::MANAGED_NAME
        } else {
            Self::NAME
        }
    }

    fn workspace_name(&self) -> &WorkspaceName {
        &self.checkout_state.workspace_name
    }

    fn operation_id(&self) -> &OperationId {
        &self.checkout_state.operation_id
    }

    fn tree(&self) -> Result<&MergedTree, WorkingCopyStateError> {
        #[cfg(feature = "watchman")]
        if self.tree_state.get().is_none()
            && matches!(
                self.tree_state_settings.fsmonitor_settings,
                FsmonitorSettings::Watchman(_)
            )
        {
            return Ok(&self.tree_metadata()?.tree);
        }
        Ok(self.tree_state()?.current_tree())
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        if let Some(state) = self.tree_state.get() {
            return Ok(state.sparse_patterns());
        }
        self.sparse_patterns
            .get_or_try_init(|| self.read_sparse_patterns())
            .map(Vec::as_slice)
    }

    async fn start_mutation(&self) -> Result<Box<dyn LockedWorkingCopy>, WorkingCopyStateError> {
        let waiting = self.store.progress().stage("Waiting for working copy lock");
        let lock_path = self.state_path.join("working_copy.lock");
        let lock = FileLock::lock(lock_path).map_err(|err| WorkingCopyStateError {
            message: "Failed to lock working copy".to_owned(),
            err: err.into(),
        })?;

        drop(waiting);
        let wc = Self {
            store: self.store.clone(),
            working_copy_path: self.working_copy_path.clone(),
            state_path: self.state_path.clone(),
            // Re-read the state after taking the lock
            checkout_state: match &self.owner_metadata {
                Some(scope) => CheckoutState::load_managed(scope)?,
                None => CheckoutState::load(&self.state_path)?,
            },
            owner_metadata: self.owner_metadata.clone(),
            // Empty so we re-read the state after taking the lock
            // TODO: It's expensive to reload the whole tree. We should copy it from `self` if it
            // hasn't changed.
            tree_state: OnceCell::new(),
            #[cfg(feature = "watchman")]
            tree_metadata: OnceCell::new(),
            sparse_patterns: OnceCell::new(),
            tree_state_settings: self.tree_state_settings.clone(),
            #[cfg(feature = "watchman")]
            prepared_watchman_query: self.prepared_watchman_query.clone(),
        };
        let old_operation_id = wc.operation_id().clone();
        let old_tree = wc.tree()?.clone();
        Ok(Box::new(LockedLocalWorkingCopy {
            wc,
            old_operation_id,
            old_tree,
            tree_state_dirty: false,
            new_workspace_name: None,
            _lock: lock,
        }))
    }
}

impl LocalWorkingCopy {
    /// Name of this working copy implementation.
    pub const NAME: &str = "local";

    /// Root working copy whose authoritative state belongs to the owner database.
    pub const MANAGED_NAME: &str = "owner_working_copy_v1";

    /// Stages the root checkout and tree state under its existing workspace name.
    /// The migration coordinator holds the old working-copy lock, uses a fresh
    /// scope or exact retry, and discards the owner session on any failure.
    pub fn stage_legacy(
        state_path: &Path,
        scope: &MetadataScope,
    ) -> Result<(OperationId, WorkspaceNameBuf), WorkingCopyStateError> {
        let checkout = CheckoutState::load(state_path)?;
        if checkout.operation_id.as_bytes().len() != 64 {
            return Err(WorkingCopyStateError {
                message: "Invalid legacy checkout operation identity".to_owned(),
                err: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Expected a 64-byte operation ID",
                )
                .into(),
            });
        }
        TreeState::stage_legacy(state_path, scope).map_err(|err| WorkingCopyStateError {
            message: "Failed to import legacy tree state".to_owned(),
            err: err.into(),
        })?;
        checkout.save_managed(scope)?;
        Ok((checkout.operation_id, checkout.workspace_name))
    }

    /// Initializes root working-copy state in the owner's pending transaction.
    pub fn init_managed(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        operation_id: OperationId,
        workspace_name: WorkspaceNameBuf,
        settings: &UserSettings,
        scope: MetadataScope,
    ) -> Result<Self, WorkingCopyStateError> {
        CheckoutState {
            operation_id,
            workspace_name,
        }
        .save_managed(&scope)?;
        let tree_settings = TreeStateSettings::try_from_user_settings(settings).map_err(|err| {
            WorkingCopyStateError {
                message: "Failed to read working copy settings".to_owned(),
                err: err.into(),
            }
        })?;
        let tree = TreeState::init_managed(
            store.clone(),
            working_copy_path.clone(),
            state_path.clone(),
            &tree_settings,
            scope.clone(),
        )
        .map_err(|err| WorkingCopyStateError {
            message: "Failed to prepare owner tree state".to_owned(),
            err: err.into(),
        })?;
        let mut wc = Self::load_managed(store, working_copy_path, state_path, settings, scope)?;
        #[cfg(feature = "watchman")]
        {
            wc.prepared_watchman_query = tree.prepared_watchman_query.clone();
        }
        wc.tree_state = OnceCell::with_value(tree);
        Ok(wc)
    }

    /// Loads root working-copy state without opening checkout/tree-state files.
    pub fn load_managed(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        settings: &UserSettings,
        scope: MetadataScope,
    ) -> Result<Self, WorkingCopyStateError> {
        let checkout_state = CheckoutState::load_managed(&scope)?;
        let tree_state_settings =
            TreeStateSettings::try_from_user_settings(settings).map_err(|err| {
                WorkingCopyStateError {
                    message: "Failed to read working copy settings".to_owned(),
                    err: err.into(),
                }
            })?;
        Ok(Self {
            store,
            working_copy_path,
            state_path,
            checkout_state,
            owner_metadata: Some(scope),
            tree_state: OnceCell::new(),
            #[cfg(feature = "watchman")]
            tree_metadata: OnceCell::new(),
            sparse_patterns: OnceCell::new(),
            tree_state_settings,
            #[cfg(feature = "watchman")]
            prepared_watchman_query: Arc::default(),
        })
    }

    /// Initializes a new working copy at `working_copy_path`. The working
    /// copy's state will be stored in the `state_path` directory. The working
    /// copy will have the empty tree checked out.
    pub fn init(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        operation_id: OperationId,
        workspace_name: WorkspaceNameBuf,
        user_settings: &UserSettings,
    ) -> Result<Self, WorkingCopyStateError> {
        let checkout_state = CheckoutState {
            operation_id,
            workspace_name,
        };
        checkout_state.save(&state_path)?;
        let tree_state_settings = TreeStateSettings::try_from_user_settings(user_settings)
            .map_err(|err| WorkingCopyStateError {
                message: "Failed to read the tree state settings".to_string(),
                err: err.into(),
            })?;
        let tree_state = TreeState::init(
            store.clone(),
            working_copy_path.clone(),
            state_path.clone(),
            &tree_state_settings,
        )
        .map_err(|err| WorkingCopyStateError {
            message: "Failed to initialize working copy state".to_string(),
            err: err.into(),
        })?;
        #[cfg(feature = "watchman")]
        let prepared_watchman_query = tree_state.prepared_watchman_query.clone();
        Ok(Self {
            store,
            working_copy_path,
            state_path,
            checkout_state,
            owner_metadata: None,
            tree_state: OnceCell::with_value(tree_state),
            #[cfg(feature = "watchman")]
            tree_metadata: OnceCell::new(),
            sparse_patterns: OnceCell::new(),
            tree_state_settings,
            #[cfg(feature = "watchman")]
            prepared_watchman_query,
        })
    }

    /// Loads an existing working copy. The tree state is loaded lazily.
    pub fn load(
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        user_settings: &UserSettings,
    ) -> Result<Self, WorkingCopyStateError> {
        let checkout_state = CheckoutState::load(&state_path)?;
        let tree_state_settings = TreeStateSettings::try_from_user_settings(user_settings)
            .map_err(|err| WorkingCopyStateError {
                message: "Failed to read the tree state settings".to_string(),
                err: err.into(),
            })?;
        Ok(Self {
            store,
            working_copy_path,
            state_path,
            checkout_state,
            owner_metadata: None,
            tree_state: OnceCell::new(),
            #[cfg(feature = "watchman")]
            tree_metadata: OnceCell::new(),
            sparse_patterns: OnceCell::new(),
            tree_state_settings,
            #[cfg(feature = "watchman")]
            prepared_watchman_query: Arc::default(),
        })
    }

    /// Returns the directory where the working copy state is stored.
    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    fn read_sparse_patterns(&self) -> Result<Vec<RepoPathBuf>, WorkingCopyStateError> {
        let read = || -> Result<_, TreeStateError> {
            let path = self.state_path.join("tree_state");
            if let Some(scope) = &self.owner_metadata {
                let proto = state_db::managed_metadata(scope)
                    .map_err(|source| TreeStateError::ReadTreeState { path, source })?;
                return Ok(sparse_patterns_from_proto(proto.sparse_patterns.as_ref()));
            }
            let source = file_state_cache::source_signature(&path);
            if let Some(source) = source
                && state_db::cache_safe(&self.state_path)
                && let Some(proto) = file_state_cache::sparse(&self.state_path, source)
            {
                return Ok(sparse_patterns_from_proto(proto.sparse_patterns.as_ref()));
            }
            if let Ok(mut file) = File::open(&path)
                && state_db::is_database(&mut file).map_err(|source| {
                    TreeStateError::ReadTreeState {
                        path: path.clone(),
                        source,
                    }
                })?
            {
                let metadata =
                    state_db::metadata(&path).map_err(|source| TreeStateError::ReadTreeState {
                        path: path.clone(),
                        source,
                    })?;
                return Ok(sparse_patterns_from_proto(
                    metadata.sparse_patterns.as_ref(),
                ));
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(vec![RepoPathBuf::root()]);
                }
                Err(source) => {
                    return Err(TreeStateError::ReadTreeState { path, source });
                }
            };
            // Observation needs only the sparse rules. The full state is read
            // again under the working-copy lock before mutation.
            let proto = SparseTreeState::decode(bytes.as_slice())
                .map_err(|source| TreeStateError::DecodeTreeState { path, source })?;
            Ok(sparse_patterns_from_proto(proto.sparse_patterns.as_ref()))
        };
        read().map_err(|err| WorkingCopyStateError {
            message: "Failed to read working copy state".to_owned(),
            err: err.into(),
        })
    }

    #[instrument(skip_all)]
    fn tree_state(&self) -> Result<&TreeState, WorkingCopyStateError> {
        self.tree_state.get_or_try_init(|| {
            let load = || match &self.owner_metadata {
                Some(scope) => TreeState::load_managed(
                    self.store.clone(),
                    self.working_copy_path.clone(),
                    self.state_path.clone(),
                    &self.tree_state_settings,
                    scope.clone(),
                ),
                None => TreeState::load(
                    self.store.clone(),
                    self.working_copy_path.clone(),
                    self.state_path.clone(),
                    &self.tree_state_settings,
                ),
            };
            let state = load().map_err(|err| WorkingCopyStateError {
                message: "Failed to read working copy state".to_string(),
                err: err.into(),
            })?;
            #[cfg(feature = "watchman")]
            let state = TreeState {
                prepared_watchman_query: self.prepared_watchman_query.clone(),
                ..state
            };
            Ok(state)
        })
    }

    /// Reuses a successful preflight query only while its source state is unchanged.
    #[cfg(feature = "watchman")]
    pub fn prepare_watchman_query(
        &self,
        previous_clock: crate::protos::local_working_copy::WatchmanClock,
        config: WatchmanConfig,
        result: (watchman::Clock, Option<Vec<PathBuf>>),
    ) {
        if let Some(sources) =
            watchman_query_sources(&self.state_path, self.owner_metadata.as_ref())
        {
            *self.prepared_watchman_query.lock().unwrap() = Some(PreparedWatchmanQuery {
                sources,
                previous_clock: Some(previous_clock),
                config,
                shared: false,
                result: Ok(result),
            });
        }
    }

    /// Installs a shared query whose coverage was checked by the snapshot owner.
    /// A concurrent state change forces a full crawl, without issuing another query.
    #[cfg(feature = "watchman")]
    pub fn prepare_shared_watchman_query(
        &self,
        previous_clock: Option<crate::protos::local_working_copy::WatchmanClock>,
        config: WatchmanConfig,
        result: (watchman::Clock, Option<Vec<PathBuf>>),
    ) {
        let prepared = PreparedWatchmanQuery::prepare_shared(
            &self.state_path,
            self.owner_metadata.as_ref(),
            previous_clock,
            config,
            result,
        );
        *self.prepared_watchman_query.lock().unwrap() = Some(prepared);
    }

    /// Returns the last clock for the shared Watchman query.
    #[cfg(all(feature = "watchman", feature = "git"))]
    pub async fn snapshot_coverage_clock(
        &self,
    ) -> Result<Option<crate::protos::local_working_copy::WatchmanClock>, WorkingCopyStateError>
    {
        // The helper can outlive its snapshot lock. Reload under a new lock so
        // a concurrent snapshot cannot publish a stale clock.
        let locked = self.start_mutation().await?;
        let local = locked
            .downcast_ref::<LockedLocalWorkingCopy>()
            .expect("local working copy");
        if let Some(state) = local.wc.tree_state.get() {
            return Ok(state.watchman_clock.clone());
        }
        let metadata = local.wc.tree_metadata()?;
        Ok(metadata.proto.watchman_clock.clone())
    }

    fn tree_state_mut(&mut self) -> Result<&mut TreeState, WorkingCopyStateError> {
        self.tree_state()?; // ensure loaded
        Ok(self.tree_state.get_mut().unwrap())
    }

    /// Returns the recorded states of all tracked files.
    pub fn file_states(&self) -> Result<FileStates<'_>, WorkingCopyStateError> {
        Ok(self.tree_state()?.file_states())
    }

    /// Queries Watchman for changed files. See [`TreeState::query_watchman()`].
    #[cfg(feature = "watchman")]
    pub async fn query_watchman(
        &self,
        config: &WatchmanConfig,
    ) -> Result<(watchman::Clock, Option<Vec<PathBuf>>), WorkingCopyStateError> {
        self.tree_state()?
            .query_watchman(config)
            .await
            .map_err(|err| WorkingCopyStateError {
                message: "Failed to query watchman".to_string(),
                err: err.into(),
            })
    }

    /// Returns whether a Watchman trigger is registered for the working copy.
    #[cfg(feature = "watchman")]
    pub async fn is_watchman_trigger_registered(
        &self,
        config: &WatchmanConfig,
    ) -> Result<bool, WorkingCopyStateError> {
        self.tree_state()?
            .is_watchman_trigger_registered(config)
            .await
            .map_err(|err| WorkingCopyStateError {
                message: "Failed to query watchman".to_string(),
                err: err.into(),
            })
    }
}

/// Factory for [`LocalWorkingCopy`].
pub struct LocalWorkingCopyFactory {}

impl WorkingCopyFactory for LocalWorkingCopyFactory {
    fn init_working_copy(
        &self,
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        operation_id: OperationId,
        workspace_name: WorkspaceNameBuf,
        settings: &UserSettings,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        Ok(Box::new(LocalWorkingCopy::init(
            store,
            working_copy_path,
            state_path,
            operation_id,
            workspace_name,
            settings,
        )?))
    }

    fn load_working_copy(
        &self,
        store: Arc<Store>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        settings: &UserSettings,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        Ok(Box::new(LocalWorkingCopy::load(
            store,
            working_copy_path,
            state_path,
            settings,
        )?))
    }
}

/// A working copy that's locked on disk. The lock is held until you call
/// `finish()` or `discard()`.
pub struct LockedLocalWorkingCopy {
    wc: LocalWorkingCopy,
    old_operation_id: OperationId,
    old_tree: MergedTree,
    tree_state_dirty: bool,
    new_workspace_name: Option<WorkspaceNameBuf>,
    _lock: FileLock,
}

impl LockedLocalWorkingCopy {
    /// Replaces the filesystem monitor setting used by snapshots and returns
    /// the previous setting.
    pub fn replace_fsmonitor_settings(
        &mut self,
        fsmonitor_settings: FsmonitorSettings,
    ) -> FsmonitorSettings {
        let old_settings = std::mem::replace(
            &mut self.wc.tree_state_settings.fsmonitor_settings,
            fsmonitor_settings.clone(),
        );
        if let Some(tree_state) = self.wc.tree_state.get_mut() {
            tree_state.fsmonitor_settings = fsmonitor_settings;
        }
        old_settings
    }

    /// Materializes cached LFS payloads without changing the recorded tree.
    #[cfg(feature = "git")]
    pub async fn checkout_lfs(&mut self) -> Result<CheckoutStats, CheckoutError> {
        self.checkout_lfs_matching(&EverythingMatcher).await
    }

    /// Materializes cached LFS payloads only at paths selected by the matcher.
    #[cfg(feature = "git")]
    pub async fn checkout_lfs_matching(
        &mut self,
        matcher: &dyn Matcher,
    ) -> Result<CheckoutStats, CheckoutError> {
        self.checkout_lfs_matching_impl(matcher, false).await
    }

    /// Restores available cached contents, reporting unusable objects individually.
    #[cfg(feature = "git")]
    pub async fn checkout_cached_lfs(
        &mut self,
        matcher: &dyn Matcher,
    ) -> Result<CheckoutStats, CheckoutError> {
        self.checkout_lfs_matching_impl(matcher, true).await
    }

    #[cfg(feature = "git")]
    async fn checkout_lfs_matching_impl(
        &mut self,
        matcher: &dyn Matcher,
        best_effort: bool,
    ) -> Result<CheckoutStats, CheckoutError> {
        let state = self.wc.tree_state_mut()?;
        #[cfg(feature = "watchman")]
        let proof = state.snapshot_proof.take();
        let (stats, changed) = state.checkout_lfs(matcher, best_effort).await?;
        #[cfg(feature = "watchman")]
        if !changed {
            state.snapshot_proof = proof;
        }
        self.tree_state_dirty |= changed;
        Ok(stats)
    }
}

#[async_trait]
impl LockedWorkingCopy for LockedLocalWorkingCopy {
    fn old_operation_id(&self) -> &OperationId {
        &self.old_operation_id
    }

    fn old_tree(&self) -> &MergedTree {
        &self.old_tree
    }

    async fn snapshot(
        &mut self,
        options: &SnapshotOptions,
    ) -> Result<(MergedTree, SnapshotStats), SnapshotError> {
        #[cfg(feature = "watchman")]
        if self.wc.tree_state.get().is_none()
            && let Some(tree) = self.wc.snapshot_unchanged(options).await?
        {
            return Ok((tree, SnapshotStats::default()));
        }
        let tree_state = self.wc.tree_state_mut()?;
        let (is_dirty, stats) = tree_state.snapshot(options).await?;
        self.tree_state_dirty |= is_dirty;
        Ok((tree_state.current_tree().clone(), stats))
    }

    async fn check_out(&mut self, commit: &Commit) -> Result<CheckoutStats, CheckoutError> {
        // TODO: Write a "pending_checkout" file with the new TreeId so we can
        // continue an interrupted update if we find such a file.
        let new_tree = commit.tree();
        let tree_state = self.wc.tree_state_mut()?;
        let stats = if tree_state.tree.tree_ids_and_labels() != new_tree.tree_ids_and_labels() {
            #[cfg(feature = "watchman")]
            let proof = tree_state.take_checkout_proof(self.tree_state_dirty);
            #[cfg(feature = "watchman")]
            let preserve_coverage = proof.is_some();
            #[cfg(not(feature = "watchman"))]
            let preserve_coverage = false;
            let (stats, _preserves_coverage) = tree_state
                .check_out_with_coverage(&new_tree, preserve_coverage)
                .await?;
            #[cfg(feature = "watchman")]
            if _preserves_coverage
                && ((stats.added_files == 0 && stats.removed_files == 0)
                    || tree_state.owner_metadata.as_ref().is_some_and(|scope| {
                        scope.records("module-status", b"").is_ok_and(|modules| modules.is_empty())
                    }))
            {
                tree_state.snapshot_proof = proof;
            }

            self.tree_state_dirty = true;
            stats
        } else {
            CheckoutStats::default()
        };
        Ok(stats)
    }

    fn rename_workspace(&mut self, new_name: WorkspaceNameBuf) {
        self.new_workspace_name = Some(new_name);
    }

    async fn reset(&mut self, commit: &Commit) -> Result<(), ResetError> {
        let new_tree = commit.tree();
        self.wc.tree_state_mut()?.reset(&new_tree).await?;
        self.tree_state_dirty = true;
        Ok(())
    }

    async fn recover(&mut self, commit: &Commit) -> Result<(), ResetError> {
        let new_tree = commit.tree();
        self.wc.tree_state_mut()?.recover(&new_tree).await?;
        self.tree_state_dirty = true;
        Ok(())
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        self.wc.sparse_patterns()
    }

    async fn set_sparse_patterns(
        &mut self,
        new_sparse_patterns: Vec<RepoPathBuf>,
    ) -> Result<CheckoutStats, CheckoutError> {
        // TODO: Write a "pending_checkout" file with new sparse patterns so we can
        // continue an interrupted update if we find such a file.
        let stats = self
            .wc
            .tree_state_mut()?
            .set_sparse_patterns(new_sparse_patterns)
            .await?;
        self.tree_state_dirty = true;
        Ok(stats)
    }

    #[instrument(skip_all)]
    async fn finish(
        mut self: Box<Self>,
        operation_id: OperationId,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        assert!(
            self.tree_state_dirty
                || self.old_tree.tree_ids_and_labels() == self.wc.tree()?.tree_ids_and_labels()
        );
        if self.tree_state_dirty {
            self.wc
                .tree_state_mut()?
                .save()
                .map_err(|err| WorkingCopyStateError {
                    message: "Failed to write working copy state".to_string(),
                    err: Box::new(err),
                })?;
        }
        if self.old_operation_id != operation_id || self.new_workspace_name.is_some() {
            self.wc.checkout_state.operation_id = operation_id;
            if let Some(workspace_name) = self.new_workspace_name {
                self.wc.checkout_state.workspace_name = workspace_name;
            }
            match &self.wc.owner_metadata {
                Some(scope) => self.wc.checkout_state.save_managed(scope)?,
                None => self.wc.checkout_state.save(&self.wc.state_path)?,
            }
        }
        // TODO: Clear the "pending_checkout" file here.
        Ok(Box::new(self.wc))
    }
}

impl LockedLocalWorkingCopy {
    /// Clears the recorded Watchman clock so that the next snapshot scans the
    /// whole working copy.
    pub fn reset_watchman(&mut self) -> Result<(), SnapshotError> {
        self.wc.tree_state_mut()?.reset_watchman();
        self.tree_state_dirty = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use maplit::hashset;

    use super::*;

    fn repo_path(value: &str) -> &RepoPath {
        RepoPath::from_internal_string(value).unwrap()
    }

    fn repo_path_component(value: &str) -> &RepoPathComponent {
        RepoPathComponent::new(value).unwrap()
    }

    fn new_state(size: u64) -> FileState {
        FileState {
            file_type: FileType::Normal {
                exec_bit: ExecBit(false),
            },
            mtime: MillisSinceEpoch(0),
            size,
            materialized_conflict_data: None,
            conversion_policy: 0,
        }
    }

    #[test]
    fn created_file_cleanup_on_cancellation() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("new-file");
        let mut preparation = Box::pin(async {
            let _created = prepare_new_file(&path)?.expect("new path should be available");
            std::future::pending::<()>().await;
            Ok::<(), CheckoutError>(())
        });
        let mut context = std::task::Context::from_waker(futures::task::noop_waker_ref());
        assert!(std::future::Future::poll(preparation.as_mut(), &mut context).is_pending());
        assert!(path.exists());
        drop(preparation);
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn created_file_cleanup_without_data_read_sharing() -> testutils::TestResult {
        use std::os::windows::fs::OpenOptionsExt as _;

        const FILE_SHARE_WRITE: u32 = 0x2;
        const FILE_SHARE_DELETE: u32 = 0x4;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("write-only-file");
        let file = File::options()
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)?;
        let identity = FileIdentity::from_file_ref(&file)?;
        assert!(File::open(&path).is_err());
        let created = CreatedFile {
            disk_path: &path,
            opened: Some((file, identity)),
        };
        drop(created);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn created_file_cleanup_preserves_replacement() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("new-file");
        let moved = directory.path().join("moved-file");
        let created = prepare_new_file(&path)?.expect("new path should be available");
        fs::rename(&path, &moved)?;
        fs::write(&path, b"untracked replacement")?;
        drop(created);
        assert_eq!(fs::read(&path)?, b"untracked replacement");
        assert!(moved.is_file());
        Ok(())
    }

    #[test]
    fn created_file_write_reuses_checked_inode() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("new-file");
        let link = directory.path().join("checked-inode");
        let created = prepare_new_file(&path)?.expect("new path should be available");
        fs::hard_link(&path, &link)?;
        let mut file = open_checkout_file(&path, Some(created))?;
        std::io::Write::write_all(&mut file, b"checked contents")?;
        drop(file);
        assert_eq!(fs::read(&link)?, b"checked contents");
        assert_eq!(fs::read(&path)?, b"checked contents");
        Ok(())
    }

    #[cfg(feature = "git")]
    #[test]
    fn managed_clean_snapshot_persists_racy_boundary() -> testutils::TestResult {
        use jj_local_util::metadata::ROOT;

        use jj_core::matchers::NothingMatcher;

        if !cfg!(unix) {
            return Ok(());
        }
        let directory = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(directory.path())?;
        let database = jj_local_util::metadata::MetadataStore::initialize(file.path())?;
        let owner = Arc::new(database.session()?);
        owner.begin()?;
        let module = [2; 16];
        let mut config = jj_config::config::StackedConfig::with_defaults();
        config.add_layer(jj_config::config::ConfigLayer::parse(
            jj_config::config::ConfigSource::User,
            "user.name='Test \
             User'\nuser.email='test@example.invalid'\nsnapshot.max-new-file-size=67108864\n",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        let store = crate::tests::managed_store(directory.path(), owner.scope(module, ROOT), &settings)?;
        let tree_settings = TreeStateSettings::try_from_user_settings(&settings)?;
        let root = directory.path().join("working-copy");
        let cache = directory.path().join("file-state-cache");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&cache)?;
        let scope = owner.scope(module, [1; 16]);
        let mut state = TreeState::init_managed(
            store.clone(),
            root.clone(),
            cache.clone(),
            &tree_settings,
            scope.clone(),
        )?;
        let mut builder = MergedTreeBuilder::new(state.current_tree().clone());
        for name in ["first", "second"] {
            let path = RepoPath::from_internal_string(name)?;
            let id = store
                .write_file(path, &mut futures::io::Cursor::new(b"original\n"))
                .block_on()?;
            builder.set_or_remove(
                path.to_owned(),
                Some(TreeValue::File {
                    id,
                    executable: false,
                    copy_id: CopyId::placeholder(),
                }),
            );
        }
        let tree = builder.write_tree().block_on()?;
        state.check_out(&tree).block_on()?;
        state.save()?;
        owner.commit()?;
        drop(state);

        let mut state = TreeState::load_managed(
            store.clone(),
            root.clone(),
            cache.clone(),
            &tree_settings,
            scope.clone(),
        )?;
        assert_eq!(state.own_mtime, MillisSinceEpoch(0));
        std::thread::sleep(Duration::from_millis(2));
        let options = SnapshotOptions {
            cancelled: None,
            submodule_updates: &[],
            base_ignores: GitIgnoreFile::empty(),
            progress: None,
            start_tracking_matcher: &EverythingMatcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: 67108864,
        };
        let generation = database.snapshot()?.generation();
        assert!(!state.snapshot(&options).block_on()?.0);
        assert_eq!(state.tree.tree_ids_and_labels(), tree.tree_ids_and_labels());
        assert!(state.own_mtime > MillisSinceEpoch(0));
        assert_eq!(database.snapshot()?.generation(), generation);
        assert!(!state.snapshot(&options).block_on()?.0);
        drop(state);
        let mut state = TreeState::load_managed(store, root.clone(), cache, &tree_settings, scope)?;
        assert!(state.own_mtime > MillisSinceEpoch(0));
        assert!(!state.snapshot(&options).block_on()?.0);
        assert_eq!(database.snapshot()?.generation(), generation);

        // A future timestamp cannot become trustworthy by advancing to "now".
        let future = std::time::SystemTime::now() + Duration::from_secs(3600);
        let path = root.join("first");
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_times(std::fs::FileTimes::new().set_modified(future))?;
        owner.begin()?;
        assert!(state.snapshot(&options).block_on()?.0);
        state.save()?;
        owner.commit()?;
        let boundary = state.own_mtime;
        assert!(!state.snapshot(&options).block_on()?.0);
        assert_eq!(state.own_mtime, boundary);
        std::fs::write(&path, b"modified\n")?;
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_times(std::fs::FileTimes::new().set_modified(future))?;
        assert!(state.snapshot(&options).block_on()?.0);
        assert_ne!(state.tree.tree_ids_and_labels(), tree.tree_ids_and_labels());
        Ok(())
    }

    #[cfg(all(feature = "git", unix))]
    #[test]
    fn managed_checkout_retains_snapshot_boundary() -> testutils::TestResult {
        use jj_local_util::metadata::ROOT;

        use jj_core::matchers::NothingMatcher;

        for remove_cache in [false, true] {
            let directory = tempfile::tempdir()?;
            let file = tempfile::NamedTempFile::new_in(directory.path())?;
            let database = jj_local_util::metadata::MetadataStore::initialize(file.path())?;
            let owner = Arc::new(database.session()?);
            owner.begin()?;
            let module = [2; 16];
            let mut config = jj_config::config::StackedConfig::with_defaults();
            config.add_layer(jj_config::config::ConfigLayer::parse(
                jj_config::config::ConfigSource::User,
                concat!(
                    "user.name='Test User'\n",
                    "user.email='test@example.invalid'\n",
                    "snapshot.max-new-file-size=67108864\n",
                ),
            )?);
            let settings = UserSettings::from_config_and_home_dir(config, None)?;
            let store = crate::tests::managed_store(directory.path(), owner.scope(module, ROOT), &settings)?;
            let tree_settings = TreeStateSettings::try_from_user_settings(&settings)?;
            let root = directory.path().join("working-copy");
            let cache = directory.path().join("file-state-cache");
            std::fs::create_dir(&root)?;
            std::fs::create_dir(&cache)?;
            let scope = owner.scope(module, [1; 16]);
            let mut state = TreeState::init_managed(
                store.clone(),
                root.clone(),
                cache.clone(),
                &tree_settings,
                scope.clone(),
            )?;
            let path = RepoPath::from_internal_string("original")?;
            let id = store
                .write_file(path, &mut futures::io::Cursor::new(b"original\n"))
                .block_on()?;
            let value = TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            };
            let mut builder = MergedTreeBuilder::new(state.current_tree().clone());
            builder.set_or_remove(path.to_owned(), Some(value.clone()));
            let tree = builder.write_tree().block_on()?;
            state.check_out(&tree).block_on()?;
            state.save()?;
            owner.commit()?;

            let options = SnapshotOptions {
                cancelled: None,
                submodule_updates: &[],
                base_ignores: GitIgnoreFile::empty(),
                progress: None,
                start_tracking_matcher: &EverythingMatcher,
                force_tracking_matcher: &NothingMatcher,
                max_new_file_size: 67108864,
            };
            std::thread::sleep(Duration::from_millis(2));
            assert!(!state.snapshot(&options).block_on()?.0);
            let boundary = state.own_mtime;
            assert!(boundary > MillisSinceEpoch(0));
            assert_eq!(
                scope.record("snapshot-mtime", b"")?,
                Some(0_i64.to_le_bytes().to_vec())
            );
            drop(state);

            let mut state = TreeState::load_managed(
                store.clone(),
                root.clone(),
                cache.clone(),
                &tree_settings,
                scope.clone(),
            )?;
            assert_eq!(state.own_mtime, boundary);
            let added = RepoPath::from_internal_string("added")?;
            let mut builder = MergedTreeBuilder::new(tree);
            builder.set_or_remove(added.to_owned(), Some(value));
            let checked_out = builder.write_tree().block_on()?;
            owner.begin()?;
            state.check_out(&checked_out).block_on()?;
            state.save()?;
            owner.commit()?;
            assert_eq!(state.own_mtime, boundary);
            drop(state);
            if remove_cache {
                std::fs::remove_dir_all(&cache)?;
                std::fs::create_dir(&cache)?;
            }

            let mut state =
                TreeState::load_managed(store, root.clone(), cache, &tree_settings, scope)?;
            assert_eq!(state.own_mtime, boundary);
            assert!(state.file_states.all().get(added).unwrap().mtime >= boundary);
            let path = root.join("added");
            let modified = std::fs::metadata(&path)?.modified()?;
            std::fs::write(&path, b"modified\n")?;
            std::fs::File::options()
                .write(true)
                .open(&path)?
                .set_times(std::fs::FileTimes::new().set_modified(modified))?;
            assert!(state.snapshot(&options).block_on()?.0);
            assert_ne!(
                state.tree.tree_ids_and_labels(),
                checked_out.tree_ids_and_labels()
            );
        }
        Ok(())
    }

    #[cfg(feature = "git")]
    #[test]
    fn managed_snapshot_validation_survives_cache_rebuild() -> testutils::TestResult {
        use jj_local_util::metadata::ROOT;

        use jj_core::matchers::NothingMatcher;

        let directory = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(directory.path())?;
        let database = jj_local_util::metadata::MetadataStore::initialize(file.path())?;
        let owner = Arc::new(database.session()?);
        owner.begin()?;
        let module = [2; 16];
        let mut config = jj_config::config::StackedConfig::with_defaults();
        config.add_layer(jj_config::config::ConfigLayer::parse(
            jj_config::config::ConfigSource::User,
            "user.name='Test User'\nuser.email='test@example.invalid'\n",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        let store = crate::tests::managed_store(directory.path(), owner.scope(module, ROOT), &settings)?;
        let tree_settings = TreeStateSettings::try_from_user_settings(&settings)?;
        let root = directory.path().join("working-copy");
        let cache = directory.path().join("file-state-cache");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&cache)?;
        let scope = owner.scope(module, [1; 16]);
        let mut state = TreeState::init_managed(
            store.clone(),
            root.clone(),
            cache.clone(),
            &tree_settings,
            scope.clone(),
        )?;
        for index in 0..1024 {
            std::fs::write(root.join(format!("file-{index:04}")), b"ordinary content\n")?;
        }
        // Keep this validation-cache test outside the racy millisecond bucket.
        std::thread::sleep(Duration::from_millis(2));
        let options = SnapshotOptions {
            cancelled: None,
            submodule_updates: &[],
            base_ignores: GitIgnoreFile::empty(),
            progress: None,
            start_tracking_matcher: &EverythingMatcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: u64::MAX,
        };
        assert!(state.snapshot(&options).block_on()?.0);
        state.save()?;
        owner.commit()?;
        let generation = database.snapshot()?.generation();
        let source = state_db::managed_source(&scope);
        let tree = state.tree.clone();
        drop(state);

        // Only derived data is lost; the owner's authoritative rows stay intact.
        for name in ["tree_state.cache", "tree_state.delta", "tree_state.sparse"] {
            let path = cache.join(name);
            if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        let mut state = TreeState::load_managed(
            store.clone(),
            root.clone(),
            cache.clone(),
            &tree_settings,
            scope.clone(),
        )?;
        assert!(cache.join("tree_state.cache").is_file());
        assert!(!state.file_states.snapshot_validated);
        assert!(!state.snapshot(&options).block_on()?.0);
        assert!(state.file_states.snapshot_validated);
        drop(state);

        let state = TreeState::load_managed(store, root, cache, &tree_settings, scope.clone())?;
        assert!(state.file_states.snapshot_validated);
        assert_eq!(state.tree.tree_ids_and_labels(), tree.tree_ids_and_labels());
        assert!(state_db::managed_source(&scope) == source);
        assert_eq!(database.snapshot()?.generation(), generation);
        Ok(())
    }

    #[test]
    fn checkout_does_not_validate_snapshot_only_settings() -> testutils::TestResult {
        let mut config = jj_config::config::StackedConfig::with_defaults();
        config.add_layer(jj_config::config::ConfigLayer::parse(
            jj_config::config::ConfigSource::Repo,
            "snapshot.max-new-file-size = 'invalid'",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        assert_eq!(
            TreeStateSettings::try_from_user_settings(&settings)?.max_new_file_size,
            None,
        );
        Ok(())
    }

    #[test]
    fn test_file_states_merge() {
        let new_static_entry = |path: &'static str, size| (repo_path(path), new_state(size));
        let new_owned_entry = |path: &str, size| (repo_path(path).to_owned(), new_state(size));
        let new_proto_entry = |path: &str, size| {
            file_state_entry_to_proto(repo_path(path).to_owned(), &new_state(size))
        };
        let data = vec![
            new_proto_entry("aa", 0),
            new_proto_entry("b#", 4), // '#' < '/'
            new_proto_entry("b/c", 1),
            new_proto_entry("b/d/e", 2),
            new_proto_entry("b/e", 3),
            new_proto_entry("bc", 5),
        ];
        let mut file_states = FileStatesMap::from_proto(data, false);

        let changed_file_states = vec![
            new_owned_entry("aa", 10),    // change
            new_owned_entry("b/d/f", 11), // add
            new_owned_entry("b/e", 12),   // change
            new_owned_entry("c", 13),     // add
        ];
        let deleted_files = hashset! {
            repo_path("b/c").to_owned(),
            repo_path("b#").to_owned(),
        };
        file_states.merge_in(changed_file_states, &deleted_files);
        assert_eq!(
            file_states.all().iter().collect_vec(),
            vec![
                new_static_entry("aa", 10),
                new_static_entry("b/d/e", 2),
                new_static_entry("b/d/f", 11),
                new_static_entry("b/e", 12),
                new_static_entry("bc", 5),
                new_static_entry("c", 13),
            ],
        );
    }

    #[test]
    fn test_file_states_lookup() {
        let new_proto_entry = |path: &str, size| {
            file_state_entry_to_proto(repo_path(path).to_owned(), &new_state(size))
        };
        let data = vec![
            new_proto_entry("aa", 0),
            new_proto_entry("b/c", 1),
            new_proto_entry("b/d/e", 2),
            new_proto_entry("b/e", 3),
            new_proto_entry("b#", 4), // '#' < '/'
            new_proto_entry("bc", 5),
        ];
        let file_states = FileStates::from_sorted(&data);

        assert_eq!(
            file_states.prefixed(repo_path("")).paths().collect_vec(),
            ["aa", "b/c", "b/d/e", "b/e", "b#", "bc"].map(repo_path)
        );
        assert!(file_states.prefixed(repo_path("a")).is_empty());
        assert_eq!(
            file_states.prefixed(repo_path("aa")).paths().collect_vec(),
            ["aa"].map(repo_path)
        );
        assert_eq!(
            file_states.prefixed(repo_path("b")).paths().collect_vec(),
            ["b/c", "b/d/e", "b/e"].map(repo_path)
        );
        assert_eq!(
            file_states.prefixed(repo_path("b/d")).paths().collect_vec(),
            ["b/d/e"].map(repo_path)
        );
        assert_eq!(
            file_states.prefixed(repo_path("b#")).paths().collect_vec(),
            ["b#"].map(repo_path)
        );
        assert_eq!(
            file_states.prefixed(repo_path("bc")).paths().collect_vec(),
            ["bc"].map(repo_path)
        );
        assert!(file_states.prefixed(repo_path("z")).is_empty());

        assert!(!file_states.contains_path(repo_path("a")));
        assert!(file_states.contains_path(repo_path("aa")));
        assert!(file_states.contains_path(repo_path("b/d/e")));
        assert!(!file_states.contains_path(repo_path("b/d")));
        assert!(file_states.contains_path(repo_path("b#")));
        assert!(file_states.contains_path(repo_path("bc")));
        assert!(!file_states.contains_path(repo_path("z")));

        assert_eq!(file_states.get(repo_path("a")), None);
        assert_eq!(file_states.get(repo_path("aa")), Some(new_state(0)));
        assert_eq!(file_states.get(repo_path("b/d/e")), Some(new_state(2)));
        assert_eq!(file_states.get(repo_path("bc")), Some(new_state(5)));
        assert_eq!(file_states.get(repo_path("z")), None);
    }

    #[test]
    fn test_file_states_lookup_at() {
        let new_proto_entry = |path: &str, size| {
            file_state_entry_to_proto(repo_path(path).to_owned(), &new_state(size))
        };
        let data = vec![
            new_proto_entry("b/c", 0),
            new_proto_entry("b/d/e", 1),
            new_proto_entry("b/d#", 2), // '#' < '/'
            new_proto_entry("b/e", 3),
            new_proto_entry("b#", 4), // '#' < '/'
        ];
        let file_states = FileStates::from_sorted(&data);

        // At root
        assert_eq!(
            file_states.get_at(RepoPath::root(), repo_path_component("b")),
            None
        );
        assert_eq!(
            file_states.get_at(RepoPath::root(), repo_path_component("b#")),
            Some(new_state(4))
        );

        // At prefixed dir
        let prefixed_states = file_states.prefixed_at(RepoPath::root(), repo_path_component("b"));
        assert_eq!(
            prefixed_states.paths().collect_vec(),
            ["b/c", "b/d/e", "b/d#", "b/e"].map(repo_path)
        );
        assert_eq!(
            prefixed_states.get_at(repo_path("b"), repo_path_component("c")),
            Some(new_state(0))
        );
        assert_eq!(
            prefixed_states.get_at(repo_path("b"), repo_path_component("d")),
            None
        );
        assert_eq!(
            prefixed_states.get_at(repo_path("b"), repo_path_component("d#")),
            Some(new_state(2))
        );

        // At nested prefixed dir
        let prefixed_states = prefixed_states.prefixed_at(repo_path("b"), repo_path_component("d"));
        assert_eq!(
            prefixed_states.paths().collect_vec(),
            ["b/d/e"].map(repo_path)
        );
        assert_eq!(
            prefixed_states.get_at(repo_path("b/d"), repo_path_component("e")),
            Some(new_state(1))
        );
        assert_eq!(
            prefixed_states.get_at(repo_path("b/d"), repo_path_component("#")),
            None
        );

        // At prefixed file
        let prefixed_states = file_states.prefixed_at(RepoPath::root(), repo_path_component("b#"));
        assert_eq!(prefixed_states.paths().collect_vec(), ["b#"].map(repo_path));
        assert_eq!(
            prefixed_states.get_at(repo_path("b#"), repo_path_component("#")),
            None
        );
    }

    #[test]
    fn test_system_time_to_millis() {
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(system_time_to_millis(epoch), Some(MillisSinceEpoch(0)));
        if let Some(time) = epoch.checked_add(Duration::from_millis(1)) {
            assert_eq!(system_time_to_millis(time), Some(MillisSinceEpoch(1)));
        }
        if let Some(time) = epoch.checked_sub(Duration::from_millis(1)) {
            assert_eq!(system_time_to_millis(time), Some(MillisSinceEpoch(-1)));
        }
        if let Some(time) = epoch.checked_add(Duration::from_millis(i64::MAX as u64)) {
            assert_eq!(
                system_time_to_millis(time),
                Some(MillisSinceEpoch(i64::MAX))
            );
        }
        if let Some(time) = epoch.checked_sub(Duration::from_millis(i64::MAX as u64)) {
            assert_eq!(
                system_time_to_millis(time),
                Some(MillisSinceEpoch(-i64::MAX))
            );
        }
        if let Some(time) = epoch.checked_sub(Duration::from_millis(i64::MAX as u64 + 1)) {
            // i64::MIN could be returned, but we don't care such old timestamp
            assert_eq!(system_time_to_millis(time), None);
        }
    }
}
