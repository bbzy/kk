// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

pub(super) fn report_skipped_checkouts(
    ui: &Ui,
    skipped: Vec<(PathBuf, jj_lib::working_copy::CheckoutStats)>,
) -> std::io::Result<()> {
    for (directory, stats) in skipped {
        writeln!(
            ui.warning_default(),
            "Skipped {} conflicting working-copy updates in submodule {}.",
            stats.skipped_files,
            directory.display(),
        )?;
    }
    Ok(())
}

/// Only inspect logical working paths; a cached ancestor owns its entire subtree.
pub(super) fn warn_unmanaged(
    ui: &Ui,
    root: &std::path::Path,
    path: &jj_lib::repo_path::RepoPathBuf,
    state: &CheckoutState,
) -> Result<(), CommandError> {
    use jj_lib::submodule::managed_state::{ModuleInspection, ModuleIssue};
    if !matches!(
        state,
        CheckoutState::Cached(_) | CheckoutState::Uninitialized
    ) {
        return Ok(());
    }
    let disk = jj_lib::submodule::child_path(root, path)?;
    let reason = match ModuleInspection::read(state, &disk)?.issue(None) {
        Some(ModuleIssue::UninitializedFiles) => "uninitialized",
        Some(ModuleIssue::UnloadedFiles) => "already unloaded",
        _ => return Ok(()),
    };
    writeln!(
        ui.warning_default(),
        "Submodule {} is {reason}, but its directory is not empty.\nLocal files are not managed by kk and have been left untouched.",
        path.as_internal_file_string()
    )?;
    Ok(())
}

pub(super) fn occupied(action: &str, path: &std::path::Path) -> CommandError {
    user_error(format!(
        "Module destination is not empty: {}. Cannot {action} this submodule while unmanaged files are present.",
        path.display()
    ))
    .hinted("Move the existing files to a safe location before retrying.")
}
