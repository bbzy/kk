// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;

use clap_complete::ArgValueCompleter;
use jj_lib::bundle::sync::SyncPlan;
use jj_lib::commit::Commit;
use jj_lib::git;
use jj_lib::lfs;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;

use super::bundle::sync;
use super::submodule::sync_checkout;
use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::cli_util::WorkspaceCommandTransaction;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::complete;
use crate::ui::Ui;

/// Synchronize one revision and check out a child change over SSH
///
/// By default, snapshots the source working copy once. With `-r`, selects a
/// recorded revision without snapshotting or switching the source working copy.
/// The receiver saves its own edits and checks out a new child of the selected
/// revision. Submodules use the selected revision's pins.
/// Missing submodule objects or LFS contents are reported and left unmaterialized.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct SyncCurrentArgs {
    /// SSH destination in [user@]host:path form
    destination: String,
    /// Select exactly one recorded non-root commit
    #[arg(short, long, value_name = "REVSET")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_all))]
    revision: Option<RevisionArg>,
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
            let (workspace, commit) = if let Some(revision) = &args.revision {
                let workspace = command.workspace_helper_no_snapshot(ui).await?;
                let commit = workspace.resolve_single_rev(ui, revision).await?;
                if commit.id() == commit.store().root_commit_id() {
                    return Err(user_error("sync-current requires a non-root commit"));
                }

                (workspace, commit)
            } else {
                let workspace = command.workspace_helper(ui).await?;
                let commit = workspace
                    .get_wc_commit()
                    .await?
                    .ok_or_else(|| user_error("Source workspace has no current commit"))?;
                (workspace, commit)
            };

            let preparing = ui.progress().stage("Preparing source revision");
            let plan = SyncPlan::prepare_current(
                workspace.repo().as_ref(),
                &commit,
                workspace.workspace_root(),
            )
            .await
            .map_err(user_error)?;
            command.finish_workspace_read_preparation()?;
            drop(preparing);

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
        if let Some(paths) = &self.modules {
            tx.set_sync_module_paths(paths.clone());
        }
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
        let mut verified = BTreeMap::new();
        collect_lfs(
            workspace,
            &RepoPathBuf::root(),
            &self.input,
            &mut verified,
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
                &mut verified,
                &mut cached,
                &mut self.warnings,
            )
            .await?;
        }

        super::lfs::materialize_cached_lfs(
            workspace,
            cached,
            super::lfs::CheckoutSelection::Sync,
        )
        .await?;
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
    verified: &mut BTreeMap<(PathBuf, u64, bool), bool>,
    cached: &mut Vec<RepoPathBuf>,
    warnings: &mut Vec<String>,
) -> Result<(), CommandError> {
    let cache = lfs::Cache::from_backend(git::get_git_backend(input.store())?)?;
    let root = workspace
        .workspace_root()
        .join(prefix.as_internal_file_string());
    let entries = match lfs::list_files(input.store(), &root, &input.tree()).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            warnings.push(format!("Skipped LFS checkout in {}: {err}", root.display()));
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    let progress = input.store().progress().start(
        "Checking cached LFS objects",
        "files",
        Some(entries.len() as u64),
    );
    for entry in entries {
        let path = entry
            .path
            .components()
            .fold(prefix.clone(), |path, part| path.join(part));
        let key = (
            cache.object_path(&entry.pointer),
            entry.pointer.size,
            entry.pointer.can_materialize(),
        );
        let available = match verified.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                *slot.insert(cache.open(&entry.pointer)?.is_some())
            }
        };
        if available {
            cached.push(path);
        } else {
            warnings.push(format!(
                "LFS file {} remains a pointer because its contents are unavailable.",
                path.as_internal_file_string(),
            ));
        }
        progress.advance(1);
    }
    Ok(())
}
