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

use std::io::Write as _;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::cli_error;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Migrate a Git or colocated Jujutsu repository to kk
///
/// An ordinary Git repository must have one working directory and a .git
/// directory. Local branches become same-name bookmarks; lightweight tags and
/// real remote refs are imported. HEAD becomes the parent of a new empty working
/// change. Pending files remain untouched until a subsequent snapshot. Staged
/// changes, stash entries, annotated tags, and upstream mappings that cannot be
/// represented by same-name kk tracking must be resolved first. Linked worktrees,
/// sparse checkout, partial clones, and configuration includes are unsupported.
///
/// For a colocated Jujutsu repository, migration
/// renames .jj metadata to .kk, converts the shared Git storage to internal bare
/// storage, and disconnects secondary Git worktrees. Run from any workspace,
/// or select one with -R.
/// Commits, bookmarks, remotes, workspace revisions, sparse patterns, and local
/// files are preserved. Migration never snapshots or checks out files.
/// Obsolete Git HEAD, local mirror-ref, and @git bookkeeping is removed in one
/// new operation; earlier operations remain accessible.
/// Git indexes, reflogs, local branch/tag mirrors, stale fetch/merge metadata,
/// and rerere caches are removed. HEAD remains valid without pointing to a commit.
/// Staged content and reference targets must be retained in kk's history;
/// tag annotations must have a retaining remote tag. Otherwise migration stops
/// before changing files so the Git-only information can be preserved first.
///
/// Stop concurrent Git/Jujutsu writers first. Every affected workspace must be
/// accessible. Jujutsu defines the migrated workspace revisions, bookmarks, and tags;
/// Git HEAD and local refs do not need to match Jujutsu's synchronization records.
/// External backing, Git-only worktrees, per-worktree Git configuration, and
/// Git submodule storage, explicit core.worktree, and conditional Git includes
/// are unsupported. Rerunning also cleans leftover metadata in already migrated
/// repositories; a clean repository succeeds without changes. Rerun this command
/// to recover an interruption.
#[derive(clap::Args, Clone, Debug)]
pub struct MigrateArgs {}

pub async fn cmd_migrate(
    ui: &mut Ui,
    command: &CommandHelper,
    _args: &MigrateArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(cli_error("--at-op is not supported by kk migrate"));
    }

    if command.global_args().no_integrate_operation {
        return Err(cli_error(
            "--no-integrate-operation is not supported by kk migrate",
        ));
    }

    let selected = command
        .global_args()
        .repository
        .as_ref()
        .map_or_else(|| command.cwd().to_owned(), |path| command.cwd().join(path));
    let progress = ui.progress().stage("Migrating repository");
    let result = jj_lib::migration::migrate(command.settings(), &selected)
        .await
        .map_err(user_error)?;
    drop(progress);
    if result.changed {
        writeln!(
            ui.status(),
            "Migrated repository and {} workspaces to kk.",
            result.workspaces.len()
        )?;
    } else {
        writeln!(
            ui.status(),
            "Repository and all workspaces already support kk."
        )?;
    }

    Ok(())
}
