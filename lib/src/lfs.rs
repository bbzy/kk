// Copyright 2026 The kk Authors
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

//! Local Git LFS conversions. Stored Git blobs always remain pointers.

use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;

use futures::AsyncReadExt as _;
use jj_local_working_copy::repo_attributes::AttributeSource;
use rayon::prelude::*;

use crate::backend::TreeValue;
use crate::commit::Commit;
use crate::git::GitSubprocessCallback;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_subprocess::GitSubprocessContext;
use crate::git_subprocess::wait_with_lfs_progress;
use crate::matchers::EverythingMatcher;
use std::collections::BTreeSet;
use crate::matchers::FilesMatcher;
use crate::matchers::Matcher;
use crate::merged_tree::MergedTree;
use crate::object_id::ObjectId as _;
use crate::ref_name::RemoteName;
use crate::repo::Repo;
use crate::repo_path::RepoPath;
use crate::repo_path::RepoPathBuf;
use crate::store::Store;
use crate::merged_tree_builder::MergedTreeBuilder;
use futures::StreamExt as _;

pub use jj_git_backend::lfs::{Cache, Pointer};
use jj_local_working_copy::lfs::WorkingCopyConversion;
use jj_core::lfs_pointer::POINTER_LIMIT;

mod gc;
mod push;
mod push_context;
pub use gc::RetainedObjects;
pub(crate) use jj_git_backend::lfs_state as state;
pub use push::PushObjects;
pub use push::PushScanner;

/// An LFS pointer recorded at a path in a revision.
#[derive(Clone, Debug)]
pub struct ListEntry {
    /// Path of the tracked file, including paths outside the sparse working copy.
    pub path: RepoPathBuf,
    /// Content address and size of the recorded payload.
    pub pointer: Pointer,
    /// Whether the cache object path exists. Its contents are not verified.
    pub cached: bool,
    /// Whether the pointer is one of the alternatives in a file conflict.
    pub conflicted: bool,
}

/// Lists recorded LFS pointers using revision attributes.
///
/// Does not read working files, verify cached payloads, or transfer objects.
/// Conflicted paths
/// have one entry per distinct pointer on the added sides of the conflict.
pub async fn list_files(
    store: &Store,
    root: &Path,
    tree: &MergedTree,
) -> io::Result<Vec<ListEntry>> {
    list_files_cancellable(store, root, tree, || Ok(())).await
}

pub(crate) async fn list_files_cancellable(
    store: &Store,
    root: &Path,
    tree: &MergedTree,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<Vec<ListEntry>> {
    check()?;
    get_git_backend(store).map_err(io::Error::other)?;
    let lfs = WorkingCopyConversion::new(store, root, tree, AttributeSource::Revision)
        .await?
        .expect("Git backend was checked above");
    let mut entries = Vec::new();
    let scan = store.progress().start("Scanning LFS files", "paths", None);
    let mut tree_entries = tree.entries_matching(&EverythingMatcher);
    let mut matches = lfs.directory_matcher();
    while let Some((path, value)) = tree_entries.next().await {
        scan.advance(1);
        check()?;
        let value = value.map_err(io::Error::other)?;
        if !matches(&path)? {
            continue;
        }

        let mut pointers = Vec::new();
        for value in value.adds().flatten() {
            let TreeValue::File { id, .. } = value else {
                continue;
            };
            let reader = store.read_file(&path, id).await.map_err(io::Error::other)?;
            let mut bytes = Vec::new();
            reader.take(POINTER_LIMIT).read_to_end(&mut bytes).await?;
            if let Some(pointer) = Pointer::parse(&bytes)
                && !pointers.contains(&pointer)
            {
                pointers.push(pointer);
            }
        }

        for pointer in pointers {
            entries.push(ListEntry {
                cached: false,
                path: path.clone(),
                pointer,
                conflicted: !value.is_resolved(),
            });
        }
    }

    // Probe independent cache paths in place, preserving tree and conflict order.
    // Bound each batch so cancellation doesn't have to wait for the whole list.
    let probe = |chunk: &mut [ListEntry]| -> io::Result<()> {
        for entry in chunk {
            entry.cached = lfs.cache.object_path(&entry.pointer).try_exists()?;
        }
        Ok(())
    };
    for batch in entries.chunks_mut(1024) {
        check()?;
        if batch.len() <= 128 {
            probe(batch)?;
        } else {
            batch.par_chunks_mut(128).try_for_each(probe)?;
        }
    }
    Ok(entries)
}

/// Payload transfers performed by LFS downloads and ordinary pushes.
#[derive(Clone, Copy, Debug)]
pub enum Transfer<'a> {
    /// Download current-revision payloads for the given files, or all if empty.
    Fetch(&'a [RepoPathBuf]),
    /// Upload newly published history between the supplied reference endpoints.
    Push(
        &'a RemoteName,
        &'a str,
        Option<&'a crate::backend::CommitId>,
    ),
}

/// Checks the selected Git history for pointers without requiring git-lfs.
///
/// Uses the same blob-based scope as git-lfs push, stopping at shallow boundaries
/// and never following gitlinks. Large blobs are skipped without reading contents.
pub fn has_push_objects(repo: &dyn Repo, commit: &Commit) -> io::Result<bool> {
    if commit.id() == repo.store().root_commit_id() {
        return Ok(false);
    }
    let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
    if let Some(value) = state::get(backend, commit.id().as_bytes()) {
        return Ok(value);
    }
    let value =
        state::discover_with_progress(backend, commit.id().as_bytes(), repo.store().progress())?;
    state::flush(backend);
    Ok(value)
}

/// Runs git-lfs with the selected revision configuration and shared payload cache.
/// Pushes use a bounded reference view built from kk state; the backing
/// repository references and working files are not changed by the transfer.
pub async fn transfer(
    repo: &dyn Repo,
    root: &Path,
    commit: &Commit,
    operation: Transfer<'_>,
    options: GitSubprocessOptions,
    callback: &mut dyn GitSubprocessCallback,
) -> io::Result<()> {
    if commit.id() == repo.store().root_commit_id()
        && !matches!(operation, Transfer::Fetch(paths) if !paths.is_empty())
    {
        return Ok(());
    }

    let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
    let git_repo = backend.git_repo();
    let config = git_repo.config_snapshot();
    let remote = match operation {
        Transfer::Fetch(_) => config.string("remote.lfsdefault"),
        Transfer::Push(remote, _, _) => Some(remote.as_str().into()),
    };
    let remote = match remote {
        Some(name) => String::from_utf8(name.into()).map_err(io::Error::other)?,
        None => {
            let remotes =
                crate::git::get_all_remote_names(repo.store()).map_err(io::Error::other)?;
            if remotes.len() == 1 {
                remotes[0].as_str().to_owned()
            } else {
                "origin".to_owned()
            }
        }
    };
    let tree = commit.tree();
    let target = match operation {
        Transfer::Push(_, _, _) => commit.id().hex(),
        Transfer::Fetch(paths) => {
            let lfs =
                WorkingCopyConversion::new(repo.store(), root, &tree, AttributeSource::Revision)
                    .await?
                    .expect("Git backend was checked above");
            let scan = repo
                .store()
                .progress()
                .start("Scanning LFS files", "paths", None);
            let mut manifest = MergedTreeBuilder::new(repo.store().empty_merged_tree());
            let mut count = 0;
            let mut unmatched: BTreeSet<&RepoPath> = paths.iter().map(AsRef::as_ref).collect();
            let files_matcher = FilesMatcher::new(paths);
            let matcher: &dyn Matcher = if paths.is_empty() {
                &EverythingMatcher
            } else {
                &files_matcher
            };
            let mut tree_entries = tree.entries_matching(matcher);
            while let Some((path, value)) = tree_entries.next().await {
                scan.advance(1);
                let value = value.map_err(io::Error::other)?;
                let Some(value @ TreeValue::File { .. }) = value.as_normal() else {
                    continue;
                };
                if !lfs.matches(&path)? {
                    continue;
                }

                let TreeValue::File { id, .. } = value else {
                    unreachable!("regular file was matched above");
                };
                let reader = repo
                    .store()
                    .read_file(&path, id)
                    .await
                    .map_err(io::Error::other)?;
                let mut bytes = Vec::new();
                reader.take(POINTER_LIMIT).read_to_end(&mut bytes).await?;
                if Pointer::parse(&bytes).is_some() {
                    unmatched.remove(path.as_ref());
                    manifest.set_or_remove(path, Some(value.clone()));
                    count += 1;
                }
            }

            if let Some(path) = unmatched.first() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "No unconflicted LFS file at {:?} in the recorded current revision",
                        path.as_internal_file_string()
                    ),
                ));
            }
            if count == 0 {
                return Ok(());
            }

            // git-lfs fetch accepts tree IDs. This limits its scan to actual
            // LFS paths without adding a synthetic revision or changing refs.
            manifest.write_tree().await.map_err(io::Error::other)?.tree_ids().as_resolved().expect("LFS manifest contains only resolved files").hex()
        }
    };
    let temporary_root = std::env::var_os("TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let context_directory = tempfile::Builder::new()
        .prefix("kk-lfs-config-")
        .tempdir_in(temporary_root)?;
    let config_path =
        RepoPath::from_internal_string(".lfsconfig").expect("literal repo path is valid");
    let value = tree
        .path_value(config_path)
        .await
        .map_err(io::Error::other)?;
    let mut lfs_config = Vec::new();
    if let Some(TreeValue::File { id, .. }) = value.as_normal() {
        repo.store()
            .read_file(config_path, id)
            .await
            .map_err(io::Error::other)?
            .read_to_end(&mut lfs_config)
            .await?;
    } else if !value.is_resolved() {
        return Err(io::Error::other(
            "Resolve the .lfsconfig conflict before transferring LFS objects",
        ));
    }

    fs::write(context_directory.path().join(".lfsconfig"), lfs_config)?;
    let _transfer = repo.store().progress().stage(match operation {
        Transfer::Fetch(_) => "Downloading LFS objects",
        Transfer::Push(..) => "Uploading LFS objects",
    });
    let context = GitSubprocessContext::from_git_backend(backend, options);
    let context = if let Transfer::Push(_, _, before) = operation {
        push_context::prepare(
            &context,
            backend,
            context_directory.path(),
            before,
            repo,
            RemoteName::new(&remote),
        )?
    } else {
        context
    };
    let mut command = context.create_command();
    command
        .arg("--work-tree")
        .arg(context_directory.path())
        .args(["-c", "core.bare=false", "-c", "lfs.fetchrecentalways=false"]);
    if matches!(operation, Transfer::Push(_, _, _)) {
        command.args(["-c", "lfs.allowincompletepush=false"]);
    }
    match operation {
        Transfer::Fetch(paths) => {
            command.args(["lfs", "fetch"]);
            if !paths.is_empty() {
                // The manifest already contains exactly the requested files.
                command.args(["--include=", "--exclude="]);
            }
            command.args([&remote, &target]);
        }
        Transfer::Push(_, _, _) => {
            command.args(["lfs", "pre-push", &remote]);
            command.env_remove("GIT_LFS_SKIP_PUSH");
            // Effective original config was materialized in the bounded view.
            command
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    context_directory.path().join("empty-gitconfig"),
                )
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS");
            command.stdin(Stdio::piped());
        }
    }
    command
        .current_dir(context_directory.path())
        .stdout(Stdio::piped());
    if callback.needs_progress() {
        command.env("GIT_LFS_FORCE_PROGRESS", "1");
    } else {
        command.env_remove("GIT_LFS_FORCE_PROGRESS");
    }
    let meter = crate::git_subprocess::Meter::before_spawn(callback.transfer_progress());
    let mut child = context.spawn_cmd(command).map_err(io::Error::other)?;
    if let Transfer::Push(_, reference, before) = operation {
        let before = before
            .map(|id| id.hex())
            .unwrap_or_else(|| "0".repeat(target.len()));
        let input = format!("{reference} {target} {reference} {before}\n");
        let result = child
            .stdin
            .take()
            .expect("push stdin is piped")
            .write_all(input.as_bytes());
        if let Err(err) = result {
            drop(child.kill());
            drop(child.wait());
            return Err(err);
        }
    }
    let output =
        wait_with_lfs_progress(child, callback, &target, meter).map_err(io::Error::other)?;
    if !output.status.success() {
        let diagnostic = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        return Err(io::Error::other(format!(
            "git-lfs failed ({}):\n{}",
            output.status,
            String::from_utf8_lossy(diagnostic)
        )));
    }

    Ok(())
}

