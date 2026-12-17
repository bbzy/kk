// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;

use jj_lib::fileset::FilesetExpression;
use jj_lib::local_working_copy::CleanOptions;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::workspace::WorkingCopyFreshness;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::ui::Ui;

/// Delete ignored, untracked files and directories
///
/// Recursively deletes ignored content without snapshotting the working copy or
/// creating an operation. Tracked files, ordinary untracked files, submodules,
/// and nested repositories are preserved. Symbolic links are never followed.
/// Deleted content cannot be recovered with `kk undo`.
///
/// Without paths, cleans the current directory and its descendants. When invoked
/// outside the workspace with `-R`, cleans the selected workspace instead.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct CleanArgs {
    /// List what would be deleted without deleting anything
    #[arg(long, short = 'n')]
    dry_run: bool,

    /// Limit cleaning to these filesets (paths are relative to the current directory)
    #[arg(value_name = "FILESETS", value_hint = clap::ValueHint::AnyPath)]
    paths: Vec<String>,
}

#[instrument(skip_all)]
pub(crate) async fn cmd_clean(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &CleanArgs,
) -> Result<(), CommandError> {
    let global = command.global_args();
    if global.at_operation.is_some() || global.no_integrate_operation {
        return Err(user_error(
            "Cleaning cannot be combined with --at-operation or --no-integrate-operation.",
        ));
    }
    if global.ignore_working_copy && !args.dry_run {
        return Err(user_error(
            "Deleting files cannot be combined with --ignore-working-copy. Use --dry-run to \
             preview.",
        ));
    }

    // Fresh repositories may not have a maintenance lock yet. Initialize only
    // that lock, then load the recorded state without operation reconciliation.
    let workspace = command.load_workspace()?;
    let workspace = command
        .workspace_helper_readonly_from(ui, workspace)
        .await?;
    let cwd = workspace
        .parse_file_path(".")
        .unwrap_or_else(|_| RepoPathBuf::root());
    let expression = if args.paths.is_empty() {
        FilesetExpression::prefix_path(cwd.clone())
    } else {
        workspace.parse_file_patterns(ui, &args.paths)?
    };
    let matcher = expression.to_matcher();
    let base_ignores = workspace.base_ignores()?;
    let commit = workspace
        .get_wc_commit()
        .await?
        .ok_or_else(|| user_error("Nothing checked out in this workspace"))?;
    let locked = workspace.working_copy().start_mutation().await?;
    if !matches!(
        WorkingCopyFreshness::check_stale(locked.as_ref(), &commit, workspace.repo()).await?,
        WorkingCopyFreshness::Fresh
    ) || locked.old_tree().tree_ids_and_labels() != commit.tree().tree_ids_and_labels()
    {
        return Err(
            user_error("The working copy is stale or changed concurrently.").hinted(
                "Update the workspace with `kk workspace update-stale`, then retry cleaning.",
            ),
        );
    }
    let heads = workspace.repo().op_heads_store().get_op_heads().await?;
    if heads.as_slice() != [workspace.repo().op_id().clone()] {
        return Err(user_error(
            "Concurrent repository operation. Retry cleaning.",
        ));
    }
    let local = locked
        .downcast_ref::<LockedLocalWorkingCopy>()
        .ok_or_else(|| user_error("Cleaning requires a local working copy."))?;
    let options = CleanOptions {
        base_ignores,
        matcher: matcher.as_ref(),
        current_directory: &cwd,
        dry_run: args.dry_run,
    };
    let (action, phase) = if args.dry_run {
        ("Would remove", "Previewing ignored files")
    } else {
        ("Removed", "Cleaning ignored files")
    };
    let progress = ui.progress().start(phase, "paths", None);
    local
        .clean_ignored(&options, |path| {
            progress.advance(1);
            writeln!(
                ui.stdout(),
                "{action} {:?}",
                workspace.format_file_path(path)
            )
        })
        .map_err(|err| user_error_with_message("Failed to clean ignored files", err))?;
    Ok(())
}
