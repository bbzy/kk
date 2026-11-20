// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Write as _;
use std::path::PathBuf;

use jj_lib::backend::TreeValue;
use jj_lib::bundle::sync::SyncPlan;
use jj_lib::commit::Commit;
use jj_lib::git;
use jj_lib::lfs;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;

use super::bundle::sync;
use super::submodule::sync_checkout;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::WorkspaceCommandTransaction;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

/// Synchronize the current workspace snapshot and check out a child change over SSH
///
/// Snapshots the source working copy once. The receiver saves its own edits and
/// checks out a new child of that snapshot. Submodules use the captured pins.
/// Missing submodule objects or LFS contents are reported and left unmaterialized.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SyncCurrentArgs {
    /// SSH destination in [user@]host:path form
    destination: String,
}

pub(crate) fn cmd_sync_current(
    ui: &Ui,
    command: &CommandHelper,
    args: &SyncCurrentArgs,
) -> Result<(), CommandError> {
    let global = command.global_args();
    if global.no_integrate_operation || global.ignore_working_copy || global.at_operation.is_some()
    {
        return Err(user_error(
            "sync-current does not accept operation or working-copy overrides",
        ));
    }

    sync::parse_destination(&args.destination)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let workspace = command.workspace_helper(ui).await?;
            let commit = workspace
                .get_wc_commit()
                .await?
                .ok_or_else(|| user_error("Source workspace has no current commit"))?;
            validate_module_storage(&workspace, &commit).await?;
            let plan = SyncPlan::prepare_current(
                workspace.repo().as_ref(),
                &commit,
                workspace.workspace_root(),
            )
            .await
            .map_err(user_error)?;
            command.finish_workspace_read_preparation()?;

            let id = commit.id().hex();
            let child = sync::send_current(ui, &workspace, &plan, &args.destination, &id).await?;
            writeln!(
                ui.stdout(),
                "{}",
                serde_json::json!({"source_commit": id, "remote_commit": child})
            )?;
            Ok(())
        })
}

pub(super) struct CurrentCheckout {
    input: Commit,
    modules: Option<Vec<PathBuf>>,
    warnings: Vec<String>,
}

pub(super) async fn prepare_checkout(
    workspace: &WorkspaceCommandHelper,
    input: Commit,
) -> Result<CurrentCheckout, CommandError> {
    validate_module_storage(workspace, &input).await?;
    let mut warnings = Vec::new();
    let modules = if workspace
        .workspace()
        .repo_loader()
        .owner_metadata()
        .is_some()
    {
        let paths = sync_checkout::available_paths(workspace, &input, &mut warnings)
            .await
            .map_err(user_error)?;
        sync_checkout::reconcile_managed(workspace, &input, &paths)
            .await
            .map_err(user_error)?;
        Some(paths)
    } else {
        None
    };

    Ok(CurrentCheckout {
        input,
        modules,
        warnings,
    })
}

impl CurrentCheckout {
    pub(super) async fn checkout_child(
        &self,
        ui: &Ui,
        mut tx: WorkspaceCommandTransaction<'_>,
        name: jj_lib::ref_name::WorkspaceNameBuf,
    ) -> Result<Commit, CommandError> {
        let child = tx
            .repo_mut()
            .new_commit(vec![self.input.id().clone()], self.input.tree())
            .write()
            .await?;
        tx.repo_mut().set_wc_commit(name, child.id().clone())?;
        tx.request_submodule_checkout();
        let stats = tx
            .finish_with_checkout_stats(ui, "synchronize current workspace and create child change")
            .await
            .map_err(|err| {
                err.hinted("Sync could not finish checkout; commits may already be published.")
            })?;
        if stats.skipped_files != 0 {
            return Err(user_error(
                "Commits were synchronized, but checkout was blocked by existing files",
            ));
        }

        Ok(child)
    }

    pub(super) async fn materialize(
        mut self,
        ui: &Ui,
        workspace: &mut WorkspaceCommandHelper,
        child: &Commit,
    ) -> Result<(), CommandError> {
        if workspace.get_wc_commit_id() != Some(child.id()) {
            return Err(user_error(
                "Remote working copy did not stay at the new child change",
            ));
        }

        if workspace.working_copy().sparse_patterns()? != [RepoPathBuf::root()] {
            let (mut locked, _) = workspace.start_working_copy_mutation().await?;
            let stats = locked
                .locked_wc()
                .set_sparse_patterns(vec![RepoPathBuf::root()])
                .await
                .map_err(user_error)?;
            let operation = locked.locked_wc().old_operation_id().clone();
            locked.finish(operation).await?;
            if stats.skipped_files != 0 {
                return Err(user_error("Full checkout was blocked by existing files"));
            }
        }

        let loaded = if let Some(paths) = &self.modules {
            sync_checkout::materialize_managed(ui, workspace, paths)
                .await
                .map_err(user_error)?
        } else {
            Vec::new()
        };

        let mut cached = Vec::new();
        collect_lfs(
            workspace,
            &RepoPathBuf::root(),
            &self.input,
            &mut cached,
            &mut self.warnings,
        )
        .await?;
        for module in loaded {
            let prefix = RepoPathBuf::from_relative_path(&module.path).map_err(user_error)?;
            collect_lfs(
                workspace,
                &prefix,
                &module.commit,
                &mut cached,
                &mut self.warnings,
            )
            .await?;
        }

        super::lfs::materialize_cached_lfs(workspace, cached, false).await?;
        for warning in self.warnings {
            writeln!(ui.warning_default(), "{warning}")?;
        }
        Ok(())
    }
}

async fn collect_lfs(
    workspace: &WorkspaceCommandHelper,
    prefix: &RepoPathBuf,
    input: &Commit,
    cached: &mut Vec<RepoPathBuf>,
    warnings: &mut Vec<String>,
) -> Result<(), CommandError> {
    let cache = lfs::Cache::from_backend(git::get_git_backend(input.store())?)?;
    let root = workspace
        .workspace_root()
        .join(prefix.as_internal_file_string());
    for entry in lfs::list_files(input.store(), &root, &input.tree()).await? {
        let path = entry
            .path
            .components()
            .fold(prefix.clone(), |path, part| path.join(part));
        if cache.open(&entry.pointer)?.is_some() {
            cached.push(path);
        } else {
            warnings.push(format!(
                "LFS file {} remains a pointer because its contents are unavailable.",
                path.as_internal_file_string(),
            ));
        }
    }
    Ok(())
}

async fn validate_module_storage(
    workspace: &WorkspaceCommandHelper,
    input: &Commit,
) -> Result<(), CommandError> {
    if workspace
        .workspace()
        .repo_loader()
        .owner_metadata()
        .is_some()
    {
        return Ok(());
    }

    for module in super::submodule::modules_in_commit(input).await? {
        let value = input.tree().path_value(&module.path).await?;
        if matches!(value.as_normal(), Some(TreeValue::GitSubmodule(_))) {
            return Err(user_error(format!(
                "sync-current requires owner-managed submodule storage in {}",
                workspace.workspace_root().display(),
            )));
        }
    }

    Ok(())
}
