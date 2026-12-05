// Copyright 2026 The Jujutsu Authors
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

use std::fs;
use std::io;
use std::path::Path;

use itertools::Itertools as _;
use jj_lib::workspace::DefaultWorkspaceLoaderFactory;
use jj_lib::workspace::METADATA_DIR;
use jj_lib::workspace::WorkspaceLoaderFactory as _;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::print_error_sources;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::ui::Ui;

/// Clean up registrations for missing workspaces
///
/// Removes workspace registrations and recorded paths when the workspace
/// directory or its `.kk` directory is missing. This also cleans up missing
/// paths left behind by `kk workspace forget`.
///
/// Existing working-copy files, submodule storage and LFS caches are preserved.
/// Workspaces with unknown paths, inaccessible paths or existing but invalid
/// metadata are retained with a warning. The current workspace and workspaces
/// containing the shared repository are always retained.
///
/// Cleanup happens immediately. Temporarily unmounted workspaces can appear
/// missing; make them accessible before running this command. Undo restores
/// removed registrations, but cannot restore their deleted path records.
#[derive(clap::Args, Clone, Debug)]
pub struct WorkspacePruneArgs {}

#[instrument(skip_all)]
pub async fn cmd_workspace_prune(
    ui: &mut Ui,
    command: &CommandHelper,
    _args: &WorkspacePruneArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(user_error(
            "Workspace pruning cannot be used with --at-operation.",
        ));
    }
    if !command.runner_options().integrate_operation {
        return Err(user_error(
            "Workspace pruning cannot be used with --no-integrate-operation.",
        ));
    }

    let mut workspace_command = command.workspace_helper_no_snapshot(ui).await?;
    let store = workspace_command.repo().loader().workspace_store().clone();
    let paths = store.workspace_paths()?;
    let repo_path = workspace_command.repo_path();
    for name in workspace_command.repo().view().wc_commit_ids().keys() {
        if name != workspace_command.workspace_name() && !paths.contains_key(name) {
            writeln!(
                ui.warning_default(),
                "Keeping workspace '{}': no recorded path.",
                name.as_symbol(),
            )?;
        }
    }

    let mut candidates = Vec::new();
    for (name, path) in paths {
        if name == workspace_command.workspace_name()
            || path == workspace_command.workspace_root()
            || repo_path.starts_with(&path)
        {
            continue;
        }
        let result = missing_workspace_reason(&path);
        match result {
            Ok(Some(reason)) => candidates.push((name, path, reason)),
            Ok(None) => {
                // Inspect identity only to explain why an existing registration is
                // retained. Never load another repository or snapshot a workspace.
                let check = (|| {
                    let loader = DefaultWorkspaceLoaderFactory
                        .create(&path)
                        .map_err(user_error)?;
                    if dunce::canonicalize(loader.repo_path())? != repo_path {
                        return Err(user_error("The path belongs to another repository."));
                    }
                    let workspace =
                        command.load_workspace_at(&path, workspace_command.settings())?;
                    if workspace.workspace_name() != name {
                        return Err(user_error(
                            "The workspace name does not match its registration.",
                        ));
                    }
                    Ok::<_, CommandError>(())
                })();
                if let Err(err) = check {
                    writeln!(
                        ui.warning_default(),
                        "Keeping workspace '{}' at '{}': {}",
                        name.as_symbol(),
                        path.display(),
                        err.error,
                    )?;
                    print_error_sources(ui, err.error.source())?;
                }
            }
            Err(err) => {
                writeln!(
                    ui.warning_default(),
                    "Keeping workspace '{}' at '{}': {err}",
                    name.as_symbol(),
                    path.display(),
                )?;
            }
        }
    }
    if candidates.is_empty() {
        writeln!(ui.status(), "Nothing changed.")?;
        return Ok(());
    }

    let active = candidates
        .iter()
        .filter(|(name, _, _)| {
            workspace_command
                .repo()
                .view()
                .get_wc_commit_id(name)
                .is_some()
        })
        .map(|(name, _, _)| name)
        .collect_vec();
    if !active.is_empty() {
        // Do not finish through the workspace helper: pruning must not snapshot,
        // check out files, or synchronize submodules in the invoking workspace.
        let mut tx = workspace_command.start_transaction().into_inner();
        for name in &active {
            tx.repo_mut().remove_workspace(name).await?;
        }
        tx.repo_mut().rebase_descendants().await?;
        tx.commit(format!(
            "prune workspaces {}",
            active.iter().map(|name| name.as_symbol()).join(", "),
        ))
        .await?;
    }

    let names = candidates
        .iter()
        .map(|(name, _, _)| name.as_ref())
        .collect_vec();
    store.forget_paths(&names).map_err(|err| {
        let message = if active.is_empty() {
            "Failed to clear missing workspace paths."
        } else {
            "Workspace registrations were pruned, but their path records could not be cleared."
        };
        user_error_with_message(message, err)
            .hinted("Run `kk workspace prune` again to retry path cleanup.")
    })?;
    #[cfg(feature = "watchman")]
    {
        // A directory with only its .kk metadata missing may still be in use.
        let missing_paths = candidates
            .iter()
            .filter(|(_, path, _)| {
                fs::symlink_metadata(path).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
            })
            .map(|(_, path, _)| path.clone())
            .collect_vec();
        super::watchman::release_workspace_roots(ui, &missing_paths).await?;
    }
    for (name, path, reason) in candidates {
        writeln!(
            ui.status(),
            "Pruned workspace '{}' at '{}': {reason}.",
            name.as_symbol(),
            path.display(),
        )?;
    }
    Ok(())
}

fn missing_workspace_reason(path: &Path) -> io::Result<Option<&'static str>> {
    for (path, reason) in [
        (path.to_owned(), "workspace directory is missing"),
        (path.join(METADATA_DIR), ".kk directory is missing"),
    ] {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("'{}' is not a directory", path.display()),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Some(reason)),
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}
