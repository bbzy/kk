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

use crate::backend::TreeValue;
use crate::commit::Commit;
use crate::git::GitSubprocessCallback;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_subprocess::GitSubprocessContext;
use crate::git_subprocess::wait_with_progress;
use crate::matchers::EverythingMatcher;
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
const POINTER_LIMIT: u64 = 1024;

mod push;
mod push_transfer;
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
    get_git_backend(store).map_err(io::Error::other)?;
    let lfs = WorkingCopyConversion::new(store, root, tree, AttributeSource::Revision)
        .await?
        .expect("Git backend was checked above");
    let mut entries = Vec::new();
    let mut tree_entries = tree.entries_matching(&EverythingMatcher);
    while let Some((path, value)) = tree_entries.next().await {
        let value = value.map_err(io::Error::other)?;
        if !lfs.matches(&path)? {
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
                cached: lfs.cache.object_path(&pointer).try_exists()?,
                path: path.clone(),
                pointer,
                conflicted: !value.is_resolved(),
            });
        }
    }

    Ok(entries)
}

/// Payload transfers performed by LFS downloads and ordinary pushes.
#[derive(Clone, Copy, Debug)]
pub enum Transfer<'a> {
    /// Download current-revision payloads into the local cache.
    Fetch,
    /// Upload the selected revision and its history to the push destination.
    Push(&'a RemoteName, &'a PushObjects),
}

/// Checks the selected Git history for pointers without requiring git-lfs.
///
/// Uses the same blob-based scope as git-lfs push, stopping at shallow boundaries
/// and never following gitlinks. Large blobs are skipped without reading contents.
pub fn has_push_objects(repo: &dyn Repo, commit: &Commit) -> io::Result<bool> {
    Ok(PushScanner::load(repo)?.scan(commit)?.is_needed())
}

/// Runs git-lfs against the backing repository without updating refs or files.
/// A temporary configuration worktree supplies the selected `.lfsconfig`, so
/// git-lfs never obtains configuration from an unrelated bare Git HEAD.
pub async fn transfer(
    repo: &dyn Repo,
    root: &Path,
    commit: &Commit,
    operation: Transfer<'_>,
    options: GitSubprocessOptions,
    callback: &mut dyn GitSubprocessCallback,
) -> io::Result<()> {
    if commit.id() == repo.store().root_commit_id() {
        return Ok(());
    }

    let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
    let git_repo = backend.git_repo();
    let config = git_repo.config_snapshot();
    let remote = match operation {
        Transfer::Fetch => config.string("remote.lfsdefault"),
        Transfer::Push(remote, _) => Some(remote.as_str().into()),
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
    let mut target = match operation {
        Transfer::Push(_, _) => commit.id().hex(),
        Transfer::Fetch => {
            let lfs = WorkingCopyConversion::new(repo.store(), root, &tree, AttributeSource::Revision)
                .await?
                .expect("Git backend was checked above");
            let mut manifest =
                MergedTreeBuilder::new(repo.store().empty_merged_tree());
            let mut count = 0;
            let mut tree_entries = tree.entries_matching(&EverythingMatcher);
    while let Some((path, value)) = tree_entries.next().await {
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
                    manifest.set_or_remove(path, Some(value.clone()));
                    count += 1;
                }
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
    let context = GitSubprocessContext::from_git_backend(backend, options);
    let mut command = context.create_command();
    command
        .arg("--work-tree")
        .arg(context_directory.path())
        .args(["-c", "core.bare=false", "-c", "lfs.fetchrecentalways=false"]);
    if matches!(operation, Transfer::Push(_, _)) {
        command.args(["-c", "lfs.allowincompletepush=false"]);
    }
    if let Transfer::Push(_, objects) = operation {
        if git_repo.object_hash() == gix::hash::Kind::Sha1
            && let Some(upload_ref) =
                push_transfer::upload_ref(&context, context_directory.path(), &remote, &target)
        {
            target = objects.write_tree(&git_repo)?;
            // RefUpdate in git-lfs uses the tracking ref for its batch request.
            // Override only this subprocess: no temporary ref or commit is made.
            command.args([
                "-c",
                "push.default=upstream",
                "-c",
                &format!("branch.{target}.merge={upload_ref}"),
            ]);
            tracing::debug!(%target, "using cached LFS pointer tree");
        } else {
            tracing::debug!(%target, "using full-history LFS transfer");
        }
    }
    command.args([
        "lfs",
        match operation {
            Transfer::Fetch => "fetch",
            Transfer::Push(_, _) => "push",
        },
    ]);
    if matches!(operation, Transfer::Push(_, _)) {
        // Remote Git refs do not guarantee that their LFS payloads were uploaded.
        command.arg("--all");
    }
    command
        .args([remote, target])
        .current_dir(context_directory.path())
        .stdout(Stdio::piped());
    let output = wait_with_progress(
        context.spawn_cmd(command).map_err(io::Error::other)?,
        callback,
    )
    .map_err(io::Error::other)?;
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

