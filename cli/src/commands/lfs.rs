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

use std::io::Write as _;

use jj_lib::git::GitSubprocessOptions;
use jj_lib::lfs;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
use jj_lib::repo::Repo as _;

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
    /// Download current-revision LFS objects without updating working files
    Fetch,
    /// Replace unchanged current-revision pointers with cached file contents
    Checkout,
    /// Download current-revision LFS objects and materialize working files
    Pull,
    /// Upload current-revision LFS objects and history without pushing Git refs
    Push,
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
    if matches!(subcommand, LfsCommand::List) {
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
    }
    let materialize = matches!(subcommand, LfsCommand::Checkout | LfsCommand::Pull);
    if materialize {
        workspace_command.check_working_copy_writable()?;
    }

    let transfer = match subcommand {
        LfsCommand::Fetch | LfsCommand::Pull => Some(lfs::Transfer::Fetch),
        LfsCommand::Push => Some(lfs::Transfer::Push),
        LfsCommand::List | LfsCommand::Checkout => None,
    };
    let transfer_result = if let Some(operation) = transfer {
        writeln!(
            ui.status(),
            "{} LFS objects for the recorded current revision.",
            match operation {
                lfs::Transfer::Fetch => "Fetching",
                lfs::Transfer::Push => "Uploading",
            }
        )?;
        let options = GitSubprocessOptions::from_settings(workspace_command.settings())?;
        lfs::transfer(
            repo.as_ref(),
            workspace_command.workspace_root(),
            &commit,
            operation,
            options,
            &mut GitSubprocessUi::new(ui),
        )
        .await
        .map_err(|err| user_error_with_message("LFS transfer failed", err))
    } else {
        Ok(())
    };

    if materialize {
        let (mut locked_workspace, _) = workspace_command.start_working_copy_mutation().await?;
        let working_copy = locked_workspace
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .ok_or_else(|| user_error("LFS checkout requires a local working copy"))?;
        let stats = working_copy
            .checkout_lfs()
            .await
            .map_err(|err| user_error_with_message("LFS checkout failed", err))?;
        locked_workspace.finish(repo.op_id().clone()).await?;
        writeln!(
            ui.status(),
            "Materialized {} LFS files.",
            stats.updated_files
        )?;
    }

    transfer_result
}
