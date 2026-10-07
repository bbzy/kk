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

use std::io::Write as _;

use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::cli_util::print_snapshot_stats;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Update a workspace that has become stale
///
/// See the [stale working copy documentation] for more information.
///
/// [stale working copy documentation]:
///     https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy
#[derive(clap::Args, Clone, Debug)]
pub struct WorkspaceUpdateStaleArgs {
    /// Update all registered workspaces in this repository
    #[arg(long)]
    all: bool,
}

#[instrument(skip_all)]
pub async fn cmd_workspace_update_stale(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &WorkspaceUpdateStaleArgs,
) -> Result<(), CommandError> {
    if args.all {
        return update_all(ui, command).await;
    }

    let (workspace_command, stats) = command.recover_stale_working_copy(ui).await?;
    print_snapshot_stats(ui, &stats, workspace_command.env().path_converter())?;

    Ok(())
}

async fn update_all(ui: &mut Ui, command: &CommandHelper) -> Result<(), CommandError> {
    if !command.is_at_head_operation()
        || command.global_args().ignore_working_copy
        || command.global_args().no_integrate_operation
    {
        return Err(user_error(
            "Updating all workspaces requires the current operation and writable working copies.",
        ));
    }

    let current = command.workspace_helper_no_snapshot(ui).await?;
    let mut paths = current
        .repo()
        .loader()
        .workspace_store()
        .workspace_paths()?;
    paths.insert(
        current.workspace().workspace_name().to_owned(),
        current.workspace_root().to_owned(),
    );
    let mut targets = Vec::new();
    // Validate every active registration before snapshotting or checking out files.
    // Forgotten workspaces may still have path records and must be left alone.
    for name in current.repo().view().wc_commit_ids().keys() {
        let path = paths.get(name).ok_or_else(|| {
            user_error(format!(
                "Workspace '{}' has no recorded path.",
                name.as_symbol()
            ))
            .hinted("Run `kk workspace repair <path>`, then retry --all.")
        })?;
        let (settings, _) = command.settings_for_new_workspace(ui, path)?;
        let workspace = command.load_workspace_at(path, &settings)?;
        if workspace.workspace_name() != name
            || dunce::canonicalize(workspace.repo_path())?
                != dunce::canonicalize(current.repo_path())?
        {
            return Err(user_error(format!(
                "Recorded path for workspace '{}' does not identify that workspace in this \
                 repository.",
                name.as_symbol(),
            )));
        }

        targets.push((name.clone(), path.clone(), settings));
    }

    for (name, path, settings) in targets {
        writeln!(ui.status(), "Workspace '{}':", name.as_symbol())?;
        let workspace = command.load_workspace_at(&path, &settings)?;
        let (workspace_command, stats) = command
            .recover_stale_working_copy_from(ui, workspace)
            .await
            .map_err(|err| {
                err.hinted(format!(
                    "Stopped while updating workspace '{}'. Earlier workspace updates are \
                     preserved; retry --all after resolving the error.",
                    name.as_symbol(),
                ))
            })?;
        print_snapshot_stats(ui, &stats, workspace_command.env().path_converter())?;
    }

    Ok(())
}
