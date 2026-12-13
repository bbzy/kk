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

use std::collections::BTreeMap;
use std::io;
use std::io::Write as _;

use jj_lib::git::GitSubprocessOptions;
use jj_lib::lfs;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::matchers::FilesMatcher;
use jj_lib::metadata::Identity;
use jj_lib::metadata::ROOT;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::submodule::managed::ManagedModules;
use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::formatter::FormatterExt as _;
use crate::git_util::GitSubprocessUi;
use crate::ui::Ui;

/// Manage the contents referenced by LFS pointers
#[derive(clap::Subcommand, Clone, Debug)]
pub enum LfsCommand {
    /// List current-revision LFS files, object IDs, sizes, and cache presence
    ///
    /// Each row contains the payload's SHA-256 object ID, its size in bytes,
    /// local cache presence (present or missing), and the file path. Cache
    /// presence does not verify the payload or indicate whether the working
    /// file is materialized. Conflicted paths have one row per distinct pointer
    /// alternative, marked (conflicted).
    ///
    /// Lists the recorded current revision, including sparse exclusions, without
    /// snapshotting working files or downloading objects.
    List,
    /// Download current-revision LFS objects and restore unchanged working files
    ///
    /// Available contents replace unchanged pointers automatically. Local edits,
    /// deletions, conflicts, and sparse exclusions are preserved. Downloads do
    /// not snapshot or rewrite the revision. With --ignore-working-copy or a
    /// historical operation, only the cache is updated.
    Fetch {
        /// Exact file paths relative to the current directory (default: all LFS files)
        #[arg(value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
        paths: Vec<String>,
    },
    /// Restore unchanged working pointers from the local LFS cache
    ///
    /// Uses the recorded revision without snapshotting or contacting the remote.
    /// Local edits, deletions, conflicts, and sparse exclusions are preserved.
    Checkout {
        /// Exact file paths relative to the current directory (default: all LFS files)
        #[arg(value_name = "PATH", value_hint = clap::ValueHint::FilePath)]
        paths: Vec<String>,
    },
}

pub async fn cmd_lfs(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: &LfsCommand,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper_no_snapshot(ui).await?;
    let commit_id = workspace_command
        .get_wc_commit_id()
        .ok_or_else(|| user_error("Nothing checked out in this workspace"))?
        .clone();
    let repo = workspace_command.repo().clone();
    let commit = repo.store().get_commit_async(&commit_id).await?;
    jj_lib::git::get_git_backend(repo.store())?;
    if let LfsCommand::Checkout { paths } = subcommand {
        return checkout_cached_lfs(ui, &mut workspace_command, paths).await;
    }

    let LfsCommand::Fetch { paths } = subcommand else {
        let entries = lfs::list_files(
            repo.store(),
            workspace_command.workspace_root(),
            &commit.tree(),
        )
        .await
        .map_err(|err| user_error_with_message("Failed to list LFS files", err))?;
        ui.request_pager();
        let mut formatter = ui.stdout_formatter().into_labeled("lfs_list");
        for entry in entries {
            write!(formatter.labeled("oid"), "{}", entry.pointer.oid)?;
            write!(formatter, " ")?;
            write!(formatter.labeled("size"), "{}", entry.pointer.size)?;
            write!(formatter, " ")?;
            let cache = if entry.cached { "present" } else { "missing" };
            write!(formatter.labeled("cache").labeled(cache), "{cache}")?;
            write!(formatter, " ")?;
            write!(
                formatter.labeled("path"),
                "{}",
                workspace_command.format_file_path(&entry.path)
            )?;
            if entry.conflicted {
                write!(formatter, " ")?;
                write!(formatter.labeled("conflict"), "(conflicted)")?;
            }
            writeln!(formatter)?;
        }

        return Ok(());
    };
    let paths = paths
        .iter()
        .map(|path| workspace_command.parse_file_path(path))
        .collect::<Result<Vec<_>, _>>()?;
    writeln!(
        ui.status(),
        "Fetching LFS objects for the recorded current revision."
    )?;
    let options = GitSubprocessOptions::from_settings(workspace_command.settings())?;
    let transfer_result = lfs::transfer(
        repo.as_ref(),
        workspace_command.workspace_root(),
        &commit,
        lfs::Transfer::Fetch(&paths),
        options,
        &mut GitSubprocessUi::new(ui),
    )
    .await;
    if let Err(err) = &transfer_result
        && !paths.is_empty()
        && err.kind() == io::ErrorKind::InvalidInput
    {
        return Err(user_error(err.to_string()));
    }

    // Also restore successful downloads when another object failed to transfer.
    if workspace_command.check_working_copy_writable().is_ok() {
        let (mut locked_workspace, _) = workspace_command.start_working_copy_mutation().await?;
        let working_copy = locked_workspace
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .ok_or_else(|| user_error("Restoring LFS contents requires a local working copy"))?;
        let result = if paths.is_empty() {
            working_copy.checkout_lfs().await
        } else {
            working_copy
                .checkout_lfs_matching(&FilesMatcher::new(&paths))
                .await
        };
        let stats =
            result.map_err(|err| user_error_with_message("Failed to restore LFS contents", err))?;
        locked_workspace.finish(repo.op_id().clone()).await?;
        writeln!(
            ui.status(),
            "Materialized {} LFS files.",
            stats.updated_files
        )?;
    }

    transfer_result.map_err(|err| user_error_with_message("LFS transfer failed", err))
}

async fn checkout_cached_lfs(
    ui: &Ui,
    workspace: &mut crate::cli_util::WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    workspace.check_working_copy_writable()?;
    let paths = paths
        .iter()
        .map(|path| workspace.parse_file_path(path))
        .collect::<Result<Vec<_>, _>>()?;
    let all_paths = paths.is_empty();
    let paths = if all_paths {
        vec![
            workspace
                .parse_file_path(".")
                .unwrap_or_else(|_| jj_lib::repo_path::RepoPath::root().to_owned()),
        ]
    } else {
        paths
    };
    if !all_paths && workspace.workspace().repo_loader().owner_metadata().is_some() {
        validate_checkout_paths(workspace, &paths).await?;
    }
    let restored = materialize_cached_lfs(workspace, paths, all_paths).await?;
    writeln!(ui.status(), "Materialized {restored} LFS files.")?;
    Ok(())
}

/// Placements alone miss uninitialized gitlinks. Check only user-supplied
/// paths; sync already selects its inputs from loaded module trees.
async fn validate_checkout_paths(
    workspace: &crate::cli_util::WorkspaceCommandHelper,
    paths: &[RepoPathBuf],
) -> Result<(), CommandError> {
    use jj_lib::backend::TreeValue;

    let registry = crate::commands::submodule::managed_registry(workspace)?;
    let Some(root) = workspace.get_wc_commit().await? else {
        return Ok(());
    };
    let mut trees = BTreeMap::from([(ROOT, root.tree())]);
    for requested in paths {
        let (module, path) = lfs_checkout_destination(Some(&registry), requested.clone())?;
        if let std::collections::btree_map::Entry::Vacant(entry) = trees.entry(module) {
            let pin = ManagedModuleWorkingCopy::loaded_commit(&registry.scope(module))
                .map_err(user_error)?
                .ok_or_else(|| user_error("Submodule is not loaded"))?;
            let store = registry
                .load_store(module, workspace.settings())
                .map_err(user_error)?;
            entry.insert(store.get_commit_async(&pin).await?.tree());
        }
        for prefix in path.ancestors().filter(|prefix| !prefix.is_root()) {
            if matches!(
                trees[&module].path_value(prefix).await?.as_normal(),
                Some(TreeValue::GitSubmodule(_))
            ) {
                return Err(user_error(format!(
                    "Submodule for {requested:?} is not loaded"
                )));
            }
        }
    }
    Ok(())
}

pub(super) async fn materialize_cached_lfs(
    workspace: &mut crate::cli_util::WorkspaceCommandHelper,
    paths: Vec<RepoPathBuf>,
    all_paths: bool,
) -> Result<u64, CommandError> {
    if paths.is_empty() {
        return Ok(0);
    }

    let root = workspace.workspace_root().to_owned();
    let settings = workspace.settings().clone();
    let owner = workspace
        .workspace()
        .repo_loader()
        .owner_metadata()
        .cloned();
    let registry = owner
        .as_ref()
        .map(|_| crate::commands::submodule::managed_registry(workspace))
        .transpose()?;
    let operation = workspace.repo().op_id().clone();
    let (mut locked, _) = workspace.start_working_copy_mutation().await?;

    let mut groups = BTreeMap::new();
    for path in paths {
        let (module, path) = lfs_checkout_destination(registry.as_ref(), path)?;
        groups.entry(module).or_insert_with(Vec::new).push(path);
    }

    let mut restored = 0;
    if let Some(paths) = groups.remove(&ROOT) {
        let local = locked
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .ok_or_else(|| user_error("Restoring LFS contents requires a local working copy"))?;
        let stats = if all_paths {
            local.checkout_cached_lfs(&EverythingMatcher).await
        } else {
            local.checkout_cached_lfs(&FilesMatcher::new(&paths)).await
        };
        restored += u64::from(stats.map_err(user_error)?.updated_files);
    }

    if let Some(registry) = &registry {
        let tree_settings =
            jj_lib::local_working_copy::TreeStateSettings::try_from_user_settings(&settings)?;
        for (id, paths) in groups {
            let mut module = ManagedModuleWorkingCopy::load(
                registry.load_store(id, &settings).map_err(user_error)?,
                registry.working_directory(&root, id)?,
                root.join(".kk/managed-cache")
                    .join(jj_lib::hex_util::encode_hex(&id)),
                &tree_settings,
                registry.scope(id),
            )
            .map_err(user_error)?;
            let stats = if all_paths {
                module.checkout_cached_lfs(&EverythingMatcher).await
            } else {
                module.checkout_cached_lfs(&FilesMatcher::new(&paths)).await
            };
            restored += u64::from(stats.map_err(user_error)?.updated_files);
        }
    }

    locked.finish(operation).await?;
    if let Some(owner) = owner
        && owner.has_pending_changes()
    {
        owner.commit().map_err(user_error)?;
    }

    Ok(restored)
}

fn lfs_checkout_destination(
    registry: Option<&ManagedModules>,
    mut path: RepoPathBuf,
) -> Result<(Identity, RepoPathBuf), CommandError> {
    let mut module = ROOT;
    if let Some(registry) = registry {
        while let Some((prefix, child)) = registry
            .placements(module)?
            .into_iter()
            .find(|(prefix, _)| path.starts_with(prefix))
        {
            if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(child))
                .map_err(user_error)?
                .is_none()
            {
                return Err(user_error(format!("Submodule for {path:?} is not loaded")));
            }

            module = child;
            path = path.strip_prefix(&prefix).unwrap().to_owned();
        }
    }

    Ok((module, path))
}
