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

//! In-process access to a local KK workspace.
//!
//! Run these synchronous methods on a blocking worker. Each request owns its
//! command state and releases all repository locks before returning.

use std::path::Path;
use std::path::PathBuf;

use futures::StreamExt as _;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::matchers::FilesMatcher;
use jj_lib::matchers::Matcher;
use jj_lib::metadata::MetadataError;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use pollster::FutureExt as _;

use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::UpdateStaleRequired;
use crate::command_error::user_error;
use crate::commands::diff::DiffArgs;
use crate::commands::diff::diff_trees;
use crate::commands::file::show::render_exact_file;
use crate::commands::log::LogArgs;
use crate::commands::log::render_log;
use crate::diff_util::DiffEntryStatus;
use crate::diff_util::diff_status;
use crate::ui::OutputBuffer;
use crate::ui::Ui;

/// A local KK workspace located by its canonical root.
#[derive(Clone, Debug)]
pub struct Repository {
    root: PathBuf,
}

/// A recorded operation to be loaded by each query under a maintenance lock.
#[derive(Clone, Debug)]
pub struct ReadSnapshot {
    repository: Repository,
    operation: String,
}

/// Revisions to compare in a changed-file query.
#[derive(Clone, Copy, Debug)]
pub enum DiffScope<'a> {
    /// Compare revisions to their merged external parents.
    Change(&'a str),
    /// Compare two single revisions.
    Comparison { base: &'a str, target: &'a str },
}

/// Change to one path in a comparison.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
    pub source: Option<String>,
    pub has_conflict: bool,
}

/// The kind of change to a path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
}

/// A failed workspace operation or query.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    message: anyhow::Error,
    stale_working_copy: bool,
}

impl Error {
    /// Reports whether the working copy needs `kk workspace update-stale`.
    pub fn is_stale_working_copy(&self) -> bool {
        self.stale_working_copy
    }
}

impl From<CommandError> for Error {
    fn from(error: CommandError) -> Self {
        let stale_working_copy = error.error.is::<UpdateStaleRequired>();
        Self {
            message: error.into_anyhow(),
            stale_working_copy,
        }
    }
}

impl Repository {
    /// Finds the enclosing KK workspace without loading its operation or index.
    pub fn open(directory: &Path) -> Result<Self, Error> {
        let root = CommandHelper::embedded_workspace_root(directory)?;
        Ok(Self { root })
    }

    /// Returns the canonical workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Gets the current operation using the same resolution as `kk op log`.
    ///
    /// This may reconcile concurrent operation heads.
    pub fn latest_operation(&self) -> Result<String, Error> {
        self.request(&["--ignore-working-copy", "op", "log"], async |command| {
            let workspace = command.load_workspace()?;
            let operation = command.resolve_operation(
                &Ui::null(),
                workspace.repo_loader(),
                workspace.workspace_name(),
            )?;
            Ok(operation.id().hex())
        })
    }

    /// Captures the working copy and returns the operation from that capture.
    ///
    /// Keep any caller-side write guard until this method returns. KK owns the
    /// workspace lock, snapshot transaction, and metadata publication.
    pub fn capture_working_copy(&self) -> Result<String, Error> {
        self.request(&["util", "snapshot"], async |command| {
            let (workspace, _, _) = command.workspace_helper_for_snapshot(&Ui::null()).await?;
            Ok(workspace.repo().operation().id().hex())
        })
    }

    /// Selects an operation by hexadecimal ID or unambiguous prefix.
    ///
    /// Each query resolves the ID against the operation store, including
    /// unpublished operations. Missing or ambiguous IDs return an error.
    pub fn snapshot_at(&self, operation: &str) -> Result<ReadSnapshot, Error> {
        // The CLI reports 12 digits for private operations, and full IDs have 128.
        if !(12..=128).contains(&operation.len())
            || !operation.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(
                user_error("Expected a hexadecimal operation ID of 12 to 128 digits.").into(),
            );
        }

        Ok(ReadSnapshot {
            repository: self.clone(),
            operation: operation.to_ascii_lowercase(),
        })
    }

    fn request<T>(
        &self,
        args: &[&str],
        run: impl AsyncFnOnce(&CommandHelper) -> Result<T, CommandError>,
    ) -> Result<T, Error> {
        let command = CommandHelper::embedded_request(&self.root, None, args)?;
        finish_request(&command, run(&command).block_on())
    }
}

impl ReadSnapshot {
    /// Returns the pinned operation ID.
    pub fn operation(&self) -> &str {
        &self.operation
    }

    /// Renders revisions with the same revset, ordering, and template as `kk log -G`.
    pub fn revisions(
        &self,
        revset: Option<&str>,
        limit: usize,
        template: &str,
    ) -> Result<Vec<u8>, Error> {
        let args = LogArgs::records(revset, limit, template);
        self.read(&["log"], async |workspace| {
            let bytes = OutputBuffer::default();
            let mut ui = Ui::for_embedded(bytes.clone());
            render_log(&mut ui, workspace, &args, async |_, _| Ok(())).await?;
            Ok(bytes.take())
        })
    }

    /// Returns changed paths, including rename and copy sources.
    pub fn changed_files(
        &self,
        scope: DiffScope<'_>,
        exact_path: Option<&str>,
    ) -> Result<Vec<ChangedFile>, Error> {
        let args = match scope {
            DiffScope::Change(revset) => DiffArgs::change(revset),
            DiffScope::Comparison { base, target } => DiffArgs::comparison(base, target),
        };
        let exact_matcher = exact_path
            .map(|path| parse_path(path).map(|path| FilesMatcher::new([path])))
            .transpose()?;
        let matcher: &dyn Matcher = exact_matcher
            .as_ref()
            .map(|matcher| matcher as &dyn Matcher)
            .unwrap_or(&EverythingMatcher);
        self.read(&["diff"], async |workspace| {
            let (before, after, copies) =
                diff_trees(&Ui::null(), workspace, &args, matcher).await?;
            let mut changes = Vec::new();
            let mut entries = before.diff_with_copies(&after, matcher, &copies);
            while let Some(entry) = entries.next().await {
                let values = entry.values?;
                let status = match diff_status(&entry.path, &values) {
                    DiffEntryStatus::Modified => FileStatus::Modified,
                    DiffEntryStatus::Added => FileStatus::Added,
                    DiffEntryStatus::Removed => FileStatus::Deleted,
                    DiffEntryStatus::Renamed => FileStatus::Renamed,
                    DiffEntryStatus::Copied => FileStatus::Copied,
                };
                changes.push(ChangedFile {
                    path: entry.path.target.as_internal_file_string().to_owned(),
                    status,
                    source: entry
                        .path
                        .source
                        .map(|(path, _)| path.as_internal_file_string().to_owned()),
                    has_conflict: !values.after.is_resolved(),
                });
            }

            Ok(changes)
        })
    }

    /// Renders the file at an exact repository-relative path as `kk file show`.
    ///
    /// Missing paths return `None`. Directories and inaccessible files return
    /// an error. Symlinks and submodules render only the configured metadata.
    pub fn file(&self, revset: &str, repo_relative_path: &str) -> Result<Option<Vec<u8>>, Error> {
        let path = parse_path(repo_relative_path)?;
        let revision = RevisionArg::from(revset.to_owned());
        self.read(&["file", "show", "--", "."], async |workspace| {
            let bytes = OutputBuffer::default();
            let ui = Ui::for_embedded(bytes.clone());
            let exists = render_exact_file(&ui, workspace, &revision, path).await?;
            Ok(exists.then(|| bytes.take()))
        })
    }

    fn read<T>(
        &self,
        args: &[&str],
        run: impl AsyncFnOnce(&WorkspaceCommandHelper) -> Result<T, CommandError>,
    ) -> Result<T, Error> {
        let mut retries = 2;
        loop {
            let command = CommandHelper::embedded_request(
                self.repository.root(),
                Some(&self.operation),
                args,
            )?;
            match command.workspace_helper_readonly(&Ui::null()).block_on() {
                Ok(workspace) => {
                    return finish_request(&command, run(&workspace).block_on());
                }
                Err(error) => {
                    command.finish_session_request(false)?;
                    if retries == 0 || !metadata_changed(&error) {
                        return Err(error.into());
                    }

                    // A writer may have updated the workspace checkout record
                    // after we opened its metadata generation. Reopen at the
                    // same operation before running the query.
                    retries -= 1;
                }
            }
        }
    }
}

fn finish_request<T>(command: &CommandHelper, result: Result<T, CommandError>) -> Result<T, Error> {
    let finished = command.finish_session_request(result.is_ok());
    Ok(result.and_then(|value| finished.map(|()| value))?)
}

fn metadata_changed(error: &CommandError) -> bool {
    let mut causes = Some(error.error.as_ref() as &dyn std::error::Error);
    while let Some(cause) = causes {
        if matches!(
            cause.downcast_ref::<MetadataError>(),
            Some(MetadataError::ConcurrentWrite)
        ) {
            return true;
        }

        causes = cause.source();
    }

    false
}

fn parse_path(path: &str) -> Result<&RepoPath, CommandError> {
    if path.is_empty()
        || path.contains('\0')
        || path.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(user_error(format!(
            "Invalid repository-relative path: {path:?}"
        )));
    }

    RepoPath::from_internal_string(path).map_err(user_error)
}
