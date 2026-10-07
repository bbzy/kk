// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::SystemTime;

use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::git;
use jj_lib::op_store;
use jj_lib::operation::Operation;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::shallow;
use jj_lib::shallow::RepositoryPlan;
use jj_lib::shallow::ShallowJournal;
use jj_lib::shallow::ShallowWorkspace;

use crate::cli_util::CommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::revset_util::RevsetExpressionEvaluator;
use crate::time_util::parse_date_argument;
use crate::ui::Ui;

/// Remove eligible published immutable history
///
/// Forgets local records of untracked remote bookmarks and tags. Keeps
/// tracked refs, local refs, boundary snapshots and mutable or unpublished
/// commits. Use `--dry-run` to preview removals and operation history reset.
/// Processes initialized submodules recursively and preserves LFS payloads.
/// Subsequent fetches default to tracked refs. Use `kk fetch --unshallow`
/// to restore available history.
#[derive(clap::Args, Clone, Debug)]
pub struct ShallowArgs {
    /// Only remove commits older than this date (for example, "7 days ago")
    ///
    /// Without this option, removes all eligible ancestors of immutable heads.
    /// Dates use committer timestamps and the local time zone.
    #[arg(long, value_name = "DATE")]
    pub(crate) before: Option<String>,

    /// Show what would be removed without changing history
    #[arg(long, short = 'n')]
    pub(crate) dry_run: bool,
}

pub async fn cmd_shallow(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ShallowArgs,
) -> Result<(), CommandError> {
    let workspace = command.load_workspace()?;
    if workspace.repo_path().join("shallow-journal").exists() {
        return shallow_at(
            ui,
            command,
            args,
            workspace.workspace_root(),
            &BTreeSet::new(),
            None,
        )
        .await;
    }

    let configured_cutoff = args
        .before
        .as_deref()
        .map(|value| parse_date_argument(value, command.settings()))
        .transpose()?;
    let mut cutoff = configured_cutoff;
    let mut legacy_module_retry = false;
    let owner = workspace.repo_loader().owner_metadata();
    let module_pending = owner
        .map(|owner| jj_lib::submodule::managed_shallow::is_pending(owner))
        .transpose()?
        .unwrap_or(false);
    if let Some(owner) = owner
        && module_pending
    {
        if let Some(frozen) = jj_lib::submodule::managed_shallow::resume_cutoff(owner)? {
            cutoff = frozen;
        } else {
            legacy_module_retry = true;
        }
    }
    if owner.is_some() && !module_pending {
        // Reject stale root workspaces before preparing module maintenance.
        // Keep collection module-first so preview and execution see identical
        // parent gitlink pins. This preflight does not traverse root history.
        shallow_at_impl(
            ui,
            command,
            args,
            workspace.workspace_root(),
            &BTreeSet::new(),
            true,
            cutoff,
        )
        .await?;
    }

    super::submodule::shallow_submodules(ui, command, args, cutoff).await?;
    if legacy_module_retry {
        return Ok(());
    }
    shallow_at(
        ui,
        command,
        args,
        workspace.workspace_root(),
        &BTreeSet::new(),
        cutoff,
    )
    .await
}

/// Runs maintenance on an existing workspace without changing its placement.
pub(crate) async fn shallow_at(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ShallowArgs,
    root: &Path,
    extra_pins: &BTreeSet<CommitId>,
    cutoff: Option<i64>,
) -> Result<(), CommandError> {
    shallow_at_impl(ui, command, args, root, extra_pins, false, cutoff).await
}

async fn shallow_at_impl(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &ShallowArgs,
    root: &Path,
    extra_pins: &BTreeSet<CommitId>,
    preflight_only: bool,
    cutoff: Option<i64>,
) -> Result<(), CommandError> {
    if !command.is_at_head_operation()
        || command.global_args().ignore_working_copy
        || command.global_args().no_integrate_operation
    {
        return Err(user_error(
            "Shallow requires the current operation and all working-copy baselines",
        ));
    }
    let analyzing = ui.progress().stage("Analyzing shallow history");
    // Loading acquires the same repository lock held by other CLI commands.
    // Do not snapshot: maintenance never changes workspace files or revisions.
    let (settings, _) = command.settings_for_new_workspace(ui, root)?;
    let workspace = command.load_workspace_at(root, &settings)?;
    let repo_path = workspace.repo_path().to_owned();
    let loader = workspace.repo_loader();
    let index_store = loader
        .index_store()
        .downcast_ref::<DefaultIndexStore>()
        .ok_or_else(|| user_error("Shallow requires the default index store"))?;
    let backend = git::get_git_backend(loader.store())?;
    let git_path = backend.git_repo_path().to_owned();
    let mut journal = ShallowJournal::load(&repo_path)?;
    if let Some(journal) = &journal
        && !extra_pins.is_subset(&journal.retained)
    {
        return Err(user_error(
            "Submodule pins changed during interrupted shallow maintenance",
        ));
    }
    if args.dry_run && journal.is_some() {
        return Err(user_error(
            "Cannot preview interrupted shallow maintenance; run `kk shallow` to resume",
        ));
    }
    if journal.is_none() {
        // The normal helper resolves divergent operations by merging them.
        // Maintenance must reject divergence before that can change the repo.
        if loader.op_heads_store().get_op_heads().await?.len() != 1 {
            return Err(user_error("Shallow requires a single current operation"));
        }
        let helper = command
            .workspace_helper_readonly_from(ui, command.load_workspace_at(root, &settings)?)
            .await?;
        let repo = helper.repo();
        if repo.op_heads_store().get_op_heads().await? != vec![repo.op_id().clone()] {
            return Err(user_error("Shallow requires a single current operation"));
        }
        let history = if preflight_only {
            Default::default()
        } else {
            shallow::collect_history_with_pins(repo, extra_pins).await?
        };
        let mut immutable: BTreeSet<CommitId> = history.keys().cloned().collect();
        let mut records = Vec::new();
        for (name, expected) in repo.view().wc_commit_ids() {
            let path = loader
                .workspace_store()
                .get_workspace_path(name)
                .map_err(user_error)?
                .ok_or_else(|| user_error(format!("Workspace {name:?} has no recorded path")))?;
            let (settings, _) = command.settings_for_new_workspace(ui, &path)?;
            let mut ws = command.load_workspace_at(&path, &settings)?;
            if ws.repo_path() != repo_path || ws.workspace_name().as_str() != name.as_str() {
                return Err(user_error(format!(
                    "Workspace {name:?} no longer belongs to this repository"
                )));
            }
            let env = command.workspace_environment(ui, &ws)?;
            if !preflight_only {
                let prefixes = env.new_id_prefix_context();
                let ids: BTreeSet<_> = RevsetExpressionEvaluator::new(
                    repo.as_ref(),
                    command.revset_extensions().clone(),
                    &prefixes,
                    env.immutable_expression(),
                )
                .evaluate_to_commit_ids()
                .await?
                .try_collect()
                .await?;
                immutable.retain(|id| ids.contains(id));
            }
            let expected_tree = repo.store().get_commit(expected)?.tree();
            let mut locked = ws.start_working_copy_mutation().await?;
            let old_operation = locked.locked_wc().old_operation_id().clone();
            let old = loader.op_store().read_operation(&old_operation).await?;
            let old_view = loader.op_store().read_view(&old.view_id).await?;
            if old_view.wc_commit_ids.get(name) != Some(expected)
                || locked.locked_wc().old_tree().tree_ids_and_labels()
                    != expected_tree.tree_ids_and_labels()
            {
                return Err(user_error(format!(
                    "Workspace {name:?} is stale; update it before shallow"
                )));
            }
            records.push(ShallowWorkspace {
                path,
                name: name.as_str().to_owned(),
                old_operation,
            });
        }
        if preflight_only {
            return Ok(());
        }
        let RepositoryPlan {
            history: plan,
            view,
            forget,
        } = RepositoryPlan::calculate(repo, &history, &immutable, extra_pins, cutoff)?;
        for name in forget.keys() {
            let action = if args.dry_run {
                "Would forget"
            } else {
                "Forgetting"
            };
            writeln!(ui.status(), "{action} local tracking ref {name}")?;
        }
        if plan.to_prune.is_empty() && forget.is_empty() {
            drop(analyzing);
            if !args.dry_run {
                backend.set_shallow_mode(true)?;
            }
            writeln!(ui.status(), "No history can be removed.")?;
            return Ok(());
        }
        let mut boundaries = plan.boundaries.clone();
        for id in backend
            .git_repo()
            .shallow_commits()
            .map_err(user_error)?
            .iter()
            .flat_map(|ids| ids.iter())
        {
            let id = CommitId::from_bytes(id.as_bytes());
            if plan.retained.contains(&id) {
                boundaries.insert(id);
            }
        }
        if args.dry_run {
            drop(analyzing);
            writeln!(
                ui.status(),
                "Would remove {} commits; retain {} commits and {} shallow boundaries.",
                plan.to_prune.len(),
                plan.retained.len(),
                boundaries.len()
            )?;
            if plan.to_prune.is_empty() {
                writeln!(
                    ui.status(),
                    "Would preserve previous operation history. No changes made (dry run)."
                )?;
            } else {
                writeln!(
                    ui.status(),
                    "Would reset previous operation history. No changes made (dry run)."
                )?;
            }
            return Ok(());
        }
        let patch_commits = plan.patch_candidates(&history);
        shallow::preserve_patches(repo.store(), Some(repo.index()), backend, &patch_commits)
            .await
            .map_err(|err| user_error_with_message("Cannot preserve original patches", err))?;
        let op = op_store::Operation {
            view_id: loader.op_store().write_view(&view).await?,
            parents: vec![if plan.to_prune.is_empty() {
                repo.op_id().clone()
            } else {
                loader.op_store().root_operation_id().clone()
            }],
            metadata: jj_lib::transaction::create_op_metadata(
                command.settings(),
                "shallow history".to_owned(),
                false,
            ),
            // Keep hidden mutable history indexed and GC-protected without
            // making it visible by adding it to the view's heads.
            commit_predecessors: Some(if plan.to_prune.is_empty() {
                Default::default()
            } else {
                plan.retained
                    .iter()
                    .map(|id| (id.clone(), Vec::new()))
                    .collect()
            }),
        };
        let new_operation = loader.op_store().write_operation(&op).await?;
        let intent = ShallowJournal {
            forget,
            old_operation: repo.op_id().clone(),
            new_operation,
            boundaries,
            retained: plan.retained,
            to_prune: plan.to_prune,
            patch_commits,
            workspaces: records,
            bytes_before: shallow::storage_bytes(&git_path.join("objects"))?,
        };
        intent.save_with_owner(
            &repo_path,
            loader.owner_metadata().map(|owner| owner.as_ref()),
        )?;
        journal = Some(intent);
    }
    let journal = journal.expect("created or recovered journal");
    let heads = loader.op_heads_store().get_op_heads().await?;
    if heads
        .iter()
        .any(|id| id != &journal.old_operation && id != &journal.new_operation)
    {
        return Err(user_error(
            "Repository operation changed during interrupted shallow maintenance",
        ));
    }
    let mut workspaces = Vec::new();
    for record in &journal.workspaces {
        let (settings, _) = command.settings_for_new_workspace(ui, &record.path)?;
        let ws = command.load_workspace_at(&record.path, &settings)?;
        if ws.repo_path() != repo_path || ws.workspace_name().as_str() != record.name {
            return Err(user_error(
                "A recorded shallow workspace has moved or changed identity",
            ));
        }
        workspaces.push(ws);
    }
    let mut locked_workspaces = Vec::new();
    let intended_op = loader
        .op_store()
        .read_operation(&journal.new_operation)
        .await?;
    let intended_view = loader.op_store().read_view(&intended_op.view_id).await?;
    for (ws, record) in workspaces.iter_mut().zip(&journal.workspaces) {
        let mut locked = ws.start_working_copy_mutation().await?;
        let old = locked.locked_wc().old_operation_id();
        if old != &record.old_operation && old != &journal.new_operation {
            return Err(user_error(format!(
                "Workspace {} changed during shallow maintenance",
                record.name
            )));
        }
        let expected = intended_view
            .wc_commit_ids
            .get::<WorkspaceName>(record.name.as_str().as_ref())
            .ok_or_else(|| user_error("Recorded workspace is absent from the shallow operation"))?;
        if locked.locked_wc().old_tree().tree_ids_and_labels()
            != loader
                .store()
                .get_commit(expected)?
                .tree()
                .tree_ids_and_labels()
        {
            return Err(user_error(format!(
                "Workspace {} changed its checkout during shallow maintenance",
                record.name
            )));
        }
        locked_workspaces.push(locked);
    }
    drop(analyzing);
    let applying = ui.progress().stage("Applying shallow history");
    jj_lib::patch::verify_saved(backend, &journal.patch_commits)?;
    backend.set_shallow_mode(true)?;
    journal.remove_tracking_refs(backend)?;
    if !journal.to_prune.is_empty() {
        let mut state = backend.history_state()?.clone();
        state.set_retained(&backend.git_repo(), &journal.retained)?;
        backend.save_history_state(&state)?;
        backend.discard_legacy_history_roots(&journal.to_prune)?;
        state.write_git_boundaries(&git_path)?;
        backend.validate_snapshots(&journal.retained)?;
        index_store.reinit().map_err(user_error)?;
    }
    // Reopen the backend: shallow roots are cached for its entire lifetime.
    let fresh_workspace = command.load_workspace_at(root, &settings)?;
    let fresh_loader = fresh_workspace.repo_loader();
    let data = fresh_loader
        .op_store()
        .read_operation(&journal.new_operation)
        .await?;
    let operation = Operation::new(
        fresh_loader.op_store().clone(),
        journal.new_operation.clone(),
        data,
    );
    let fresh = fresh_loader.load_at(&operation).await?;
    fresh
        .op_heads_store()
        .update_op_heads(&heads, &journal.new_operation)
        .await?;
    for locked in locked_workspaces {
        locked.finish(journal.new_operation.clone()).await?;
    }
    if journal.to_prune.is_empty() {
        fs::remove_file(repo_path.join("shallow-journal"))?;
        writeln!(ui.status(), "Previous operation history was preserved.")?;
        return Ok(());
    }
    // All workspace baselines now refer to the replacement operation. Collection
    // may fail safely; the journal leaves the next shallow invocation resumable.
    let keep_newer = SystemTime::now();
    fresh
        .op_store()
        .gc(std::slice::from_ref(&journal.new_operation), keep_newer)
        .await?;
    git::get_git_backend(fresh.store())?.gc_after_shallow(fresh.index(), &journal.to_prune).await?;
    let bytes_after = shallow::storage_bytes(&git_path.join("objects"))?;
    fs::remove_file(repo_path.join("shallow-journal"))?;
    drop(applying);
    writeln!(
        ui.status(),
        "Removed {} commits; retained {} commits and {} shallow boundaries.",
        journal.to_prune.len(),
        journal.retained.len(),
        journal.boundaries.len()
    )?;
    writeln!(
        ui.status(),
        "Object storage: {} -> {} bytes. Previous operation history was reset.",
        journal.bytes_before,
        bytes_after
    )?;
    Ok(())
}
