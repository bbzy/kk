// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use itertools::Itertools as _;
use jj_lib::file_util::IoResultExt as _;
use jj_lib::op_store::OpStoreError;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::workspace::DefaultWorkspaceLoaderFactory;
use jj_lib::workspace::WorkspaceLoaderFactory as _;
use jj_lib::workspace::workspace_metadata_dir;
use jj_lib::workspace_repair::WorkspaceRepair;
use tracing::instrument;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::ui::Ui;

/// Restore workspace registrations and repair their paths
///
/// By default, repairs only the current workspace. Existing working-copy
/// metadata identifies the workspace and its original commit. Forgotten
/// workspaces are registered again; already registered workspaces keep their
/// current commit, including any stale working-copy state.
///
/// Files are never snapshotted or checked out. Missing history or invalid
/// working-copy metadata cannot be reconstructed. If a repository pointer is
/// broken, use `kk -R <available-workspace> workspace repair <target-path>`.
///
/// All targets are validated before repairs begin. If a metadata write fails,
/// rerun the command to finish the repair. Undo affects registrations, but
/// does not undo corrected paths or repository pointers.
#[derive(clap::Args, Clone, Debug)]
pub struct WorkspaceRepairArgs {
    /// Paths to existing workspaces (defaults to the current workspace)
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    paths: Vec<PathBuf>,

    /// Repair all known workspaces, including the main workspace
    ///
    /// Uses recorded paths plus the current and main workspace directories.
    /// Missing or invalid workspaces stop the repair before any updates.
    #[arg(long, conflicts_with = "paths")]
    all: bool,
}

struct RepairTarget {
    repair: WorkspaceRepair,
    restore_registration: bool,
    update_path: bool,
    finish_checkout: bool,
}

#[instrument(skip_all)]
pub async fn cmd_workspace_repair(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &WorkspaceRepairArgs,
) -> Result<(), CommandError> {
    if command.global_args().at_operation.is_some() {
        return Err(user_error(
            "Workspace repair cannot be used with --at-operation.",
        ));
    }
    if !command.runner_options().integrate_operation {
        return Err(user_error(
            "Workspace repair cannot be used with --no-integrate-operation.",
        ));
    }

    let mut workspace_command = command
        .workspace_helper_no_snapshot(ui)
        .await
        .map_err(|err| {
            err.hinted(
                "If the repository pointer is broken, run `kk -R <available-workspace> workspace \
                 repair <target-path>`.",
            )
        })?;
    let repo = workspace_command.repo().clone();
    let repo_path = workspace_command.repo_path();
    let store = repo.loader().workspace_store();
    let recorded_paths = store.workspace_paths()?;
    let paths = if args.all {
        let mut paths = recorded_paths.clone();
        let current = workspace_command.workspace();
        paths.insert(
            current.workspace_name().to_owned(),
            current.workspace_root().to_owned(),
        );

        // Shared submodule storage need not live inside a main workspace.
        if let Some(metadata_dir) = repo_path.parent()
            && metadata_dir.file_name().is_some_and(|name| name == ".kk")
            && let Some(root) = metadata_dir.parent()
        {
            let main = command.load_workspace_for_repair(ui, root, repo_path)?;
            paths.insert(main.workspace_name().to_owned(), root.to_owned());
        }

        for name in repo.view().wc_commit_ids().keys() {
            if !paths.contains_key(name) {
                return Err(user_error(format!(
                    "Workspace '{}' has no recorded path.",
                    name.as_symbol(),
                ))
                .hinted("Run `kk workspace repair <path>` for that workspace, then retry --all."));
            }
        }

        paths
            .into_values()
            .map(|path| dunce::canonicalize(&path).context(path))
            .try_collect()?
    } else if args.paths.is_empty() {
        BTreeSet::from([workspace_command.workspace_root().to_owned()])
    } else {
        args.paths
            .iter()
            .map(|path| {
                let path = command.cwd().join(path);
                dunce::canonicalize(&path).context(path)
            })
            .try_collect()?
    };

    let mut targets = Vec::new();
    let mut names = BTreeSet::new();
    for path in paths {
        let workspace = command.load_workspace_for_repair(ui, &path, repo_path)?;
        let name = workspace.workspace_name().to_owned();
        if !names.insert(name.clone()) {
            return Err(user_error(format!(
                "Multiple target directories identify workspace '{}'.",
                name.as_symbol(),
            )));
        }
        let repair = WorkspaceRepair::prepare(workspace, &repo)
            .await
            .map_err(|err| {
                user_error_with_message(
                    format!("Cannot repair workspace at '{}'.", path.display()),
                    err,
                )
            })?;
        let recorded_path = recorded_paths.get(&name);
        if let Some(recorded_path) = recorded_path
            && recorded_path != &path
        {
            check_recorded_path(ui, command, &repo, repo_path, &name, recorded_path, &path).await?;
        }
        let current_commit = repo.view().get_wc_commit_id(&name);
        let restore_registration = current_commit.is_none();
        let finish_checkout = restore_registration
            || (current_commit == Some(repair.recorded_commit().id())
                && has_unfinished_checkout(&repo, &repair).await?);
        targets.push(RepairTarget {
            repair,
            restore_registration,
            update_path: recorded_path != Some(&path),
            finish_checkout,
        });
    }

    if args.all {
        for name in repo
            .view()
            .wc_commit_ids()
            .keys()
            .chain(recorded_paths.keys())
        {
            if !names.contains(name) {
                return Err(user_error(format!(
                    "Cannot locate workspace '{}' at its recorded path.",
                    name.as_symbol(),
                ))
                .hinted("Run `kk workspace repair <path>` for that workspace, then retry --all."));
            }
        }
    }

    let restored_names = targets
        .iter()
        .filter(|target| target.restore_registration)
        .map(|target| target.repair.workspace().workspace_name().as_symbol())
        .collect_vec();
    let operation_id = if restored_names.is_empty() {
        repo.op_id().clone()
    } else {
        // Finishing through the workspace helper would check out files and
        // synchronize submodules. Only restore the original commit's visibility
        // and its workspace registration in the current view.
        let mut tx = workspace_command.start_transaction().into_inner();
        for target in targets.iter().filter(|target| target.restore_registration) {
            let commit = target.repair.recorded_commit();
            tx.repo_mut().add_head(commit).await?;
            tx.repo_mut().set_wc_commit(
                target.repair.workspace().workspace_name().to_owned(),
                commit.id().clone(),
            )?;
        }
        let repaired_repo = tx
            .commit(format!(
                "repair workspaces {}",
                restored_names.iter().join(", ")
            ))
            .await?;
        writeln!(
            ui.status(),
            "Restored workspace registrations: {}.",
            restored_names.iter().join(", ")
        )?;
        repaired_repo.op_id().clone()
    };

    let mut changed = false;
    for target in targets {
        let workspace = target.repair.workspace();
        let name = workspace.workspace_name().to_owned();
        let path = workspace.workspace_root().to_owned();
        let pointer_changed = target.repair.needs_pointer_update();
        let mut completed_steps = Vec::new();
        if target.restore_registration {
            completed_steps.push("registration");
        }
        let result: Result<(), CommandError> = async {
            target.repair.update_repo_pointer().map_err(user_error)?;
            if pointer_changed {
                completed_steps.push("repository pointer");
            }
            if target.update_path {
                store.add(&name, &path).map_err(|err| {
                    user_error_with_message("Failed to update the workspace path record.", err)
                })?;
                completed_steps.push("path record");
            }
            if target.finish_checkout {
                target
                    .repair
                    .finish(operation_id.clone())
                    .await
                    .map_err(|err| {
                        user_error_with_message(
                            "Failed to update the repaired checkout state.",
                            err,
                        )
                    })?;
            }
            Ok(())
        }
        .await;
        result.map_err(|err| {
            let completed = if completed_steps.is_empty() {
                String::new()
            } else {
                format!(" Completed steps: {}.", completed_steps.iter().join(", "))
            };
            err.hinted(format!(
                "Workspace repair stopped while updating metadata for '{}'.{completed} Rerun the \
                 same command to finish.",
                name.as_symbol()
            ))
        })?;
        if target.restore_registration
            || target.update_path
            || pointer_changed
            || target.finish_checkout
        {
            changed = true;
            writeln!(
                ui.status(),
                "Repaired workspace '{}' at '{}'.",
                name.as_symbol(),
                path.display()
            )?;
        }
    }
    if !changed {
        writeln!(ui.status(), "Nothing changed.")?;
    }
    Ok(())
}

async fn has_unfinished_checkout(
    repo: &ReadonlyRepo,
    repair: &WorkspaceRepair,
) -> Result<bool, CommandError> {
    // Find the operation that established this registration. Unrelated later
    // operations must not prevent retrying a failed checkout-state write. Stop
    // at the local baseline or a changed registration so ordinary path repairs
    // preserve existing stale state.
    let name = repair.workspace().workspace_name();
    let local_operation = repair.workspace().working_copy().operation_id();
    let mut operation = repo.operation().clone();
    while operation.id() != local_operation {
        let [parent_id] = operation.parent_ids() else {
            return Ok(false);
        };
        let parent = repo.loader().load_operation(parent_id).await?;
        let parent_view = parent.view().await?;
        let parent_commit = parent_view.get_wc_commit_id(name);
        if parent_commit != Some(repair.recorded_commit().id()) {
            return Ok(parent_commit.is_none()
                && operation
                    .metadata()
                    .description
                    .starts_with("repair workspaces "));
        }
        operation = parent;
    }
    Ok(false)
}

async fn check_recorded_path(
    ui: &Ui,
    command: &CommandHelper,
    repo: &ReadonlyRepo,
    repo_path: &Path,
    name: &WorkspaceName,
    recorded_path: &Path,
    target_path: &Path,
) -> Result<(), CommandError> {
    // A stale spelling (including a symlink to the same root) is not a second
    // workspace. Do not follow .kk symlinks or ignore inaccessible metadata.
    match dunce::canonicalize(recorded_path) {
        Ok(path) if path == target_path => return Ok(()),
        Ok(_) => {}
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(err) => {
            return Err(user_error_with_message(
                "Cannot inspect the recorded workspace path.",
                err,
            ));
        }
    }
    let metadata_dir = workspace_metadata_dir(recorded_path);
    match fs::symlink_metadata(&metadata_dir) {
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(err) => {
            return Err(user_error_with_message(
                "Cannot inspect recorded workspace metadata.",
                err,
            ));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(user_error(
                "Recorded workspace metadata is not a directory.",
            ));
        }
        Ok(_) => {}
    }
    // An owner locator is meaningful only in its own repository. Prove that an
    // unknown locator belongs elsewhere before trying to resolve it here. A
    // known locator must still be checked below, even if its repo pointer is
    // wrong, so an existing workspace cannot be displaced by a path repair.
    let type_path = metadata_dir.join("working_copy/type");
    if let Some(owner) = repo.loader().owner_metadata()
        && fs::read_to_string(&type_path).context(&type_path)?
            == jj_lib::local_working_copy::LocalWorkingCopy::MANAGED_NAME
    {
        let locator_path = metadata_dir.join("working_copy/owner");
        let locator = fs::read(&locator_path).context(&locator_path)?;
        let locator: jj_lib::metadata::Identity = locator
            .try_into()
            .map_err(|_| user_error("Invalid owner workspace locator at the recorded path."))?;
        if owner
            .scope(jj_lib::metadata::ROOT, jj_lib::metadata::ROOT)
            .record("workspace-names", &locator)
            .map_err(user_error)?
            .is_none()
            && let Ok(loader) = DefaultWorkspaceLoaderFactory.create(recorded_path)
            && dunce::canonicalize(loader.repo_path())? != repo_path
        {
            return Ok(());
        }
    }
    let old_workspace = command.load_workspace_for_repair(ui, recorded_path, repo_path)?;
    if old_workspace.workspace_name() != name {
        return Ok(());
    }
    match repo
        .loader()
        .load_operation(old_workspace.working_copy().operation_id())
        .await
    {
        Ok(operation) => {
            if operation.view().await?.get_wc_commit_id(name).is_some() {
                return Err(user_error(format!(
                    "Workspace '{}' is already present at '{}'.",
                    name.as_symbol(),
                    recorded_path.display(),
                )));
            }
        }
        Err(OpStoreError::ObjectNotFound { .. }) => {}
        Err(err) => {
            return Err(user_error_with_message(
                "Cannot inspect the recorded workspace operation.",
                err,
            ));
        }
    }
    // A path table entry may simply point at an unrelated repository. Only
    // disregard it when that can be established, rather than guessing from a
    // missing operation in damaged or collected metadata.
    if let Ok(loader) = DefaultWorkspaceLoaderFactory.create(recorded_path)
        && dunce::canonicalize(loader.repo_path())? != repo_path
    {
        return Ok(());
    }
    Err(user_error(format!(
        "Cannot verify the existing workspace '{}' at '{}'.",
        name.as_symbol(),
        recorded_path.display(),
    )))
}
