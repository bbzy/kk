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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::btree_map::Entry;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_lib::backend::CommitId;
use jj_lib::backend::CopyId;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::git;
use jj_lib::git::GitFetch;
use jj_lib::git::GitFetchRefExpression;
use jj_lib::git::GitSettings;
use jj_lib::matchers::Matcher as _;
use jj_lib::matchers::PrefixMatcher;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::RefName;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::str_util::StringExpression;
use jj_lib::submodule;
use jj_lib::submodule::ModulesFile;
use jj_lib::submodule::Submodule;
use jj_lib::submodule::SubmoduleState;
use jj_lib::submodule::SubmoduleStates;
use jj_lib::workspace::Workspace;
use jj_lib::workspace::workspace_metadata_dir;

use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::formatter::FormatterExt as _;
use crate::git_util::GitSubprocessUi;
use crate::git_util::load_git_import_options;
use crate::ui::Ui;

mod managed_commands;
pub(crate) use managed_commands::protect_gitlinks;
pub(crate) use managed_commands::discover_in_commit;
pub(crate) use managed_commands::registry as managed_registry;
mod managed_snapshot;
#[cfg(feature = "watchman")]
pub(crate) mod snapshot;
pub(crate) mod sync_checkout;

/// Manage Git-compatible submodules using kk child repositories
#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum SubmoduleCommand {
    Add(AddArgs),
    Unload(UnloadArgs),
    /// Create or restore missing submodule working copies
    Load(LoadArgs),
    /// List recorded and actual submodule revisions
    List(PathsArgs),
    Remove(RemoveArgs),
}

/// Add a kk repository as a submodule
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct AddArgs {
    /// Git repository URL or bare repository path
    #[arg(value_name = "URL", value_hint = clap::ValueHint::Url)]
    url: String,
    /// Destination within this workspace
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    path: String,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct PathsArgs {
    /// Include nested submodules
    #[arg(long)]
    recursive: bool,
    /// Submodule paths; omitted means all direct submodules
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    paths: Vec<String>,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct LoadArgs {
    #[command(flatten)]
    paths: PathsArgs,
    /// Load all direct submodules (also the default when no paths are given)
    #[arg(long, conflicts_with_all = ["paths", "revision"])]
    all: bool,
    /// Load one submodule at a full Git commit ID, origin branch, or tag and update its pin
    ///
    /// Requires exactly one PATH. Use refs/heads/NAME or refs/tags/NAME to
    /// disambiguate names. With --recursive, descendants use their recorded pins.
    #[arg(long, value_name = "REVISION")]
    revision: Option<String>,
}

/// Remove declarations and clean, published working copies, retaining shared repositories
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct RemoveArgs {
    /// Submodule paths to remove
    #[arg(required = true, value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    paths: Vec<String>,
}

/// Unload submodule working copies and leave empty directories
///
/// Keeps declarations, gitlinks and shared repositories. Local files and working-copy
/// metadata are cached for this workspace; `kk submodule load` restores them.
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct UnloadArgs {
    /// Submodule paths to unload, including their nested contents
    #[arg(required_unless_present = "all", value_name = "PATH", value_hint = clap::ValueHint::DirPath)]
    paths: Vec<String>,
    /// Unload all direct submodules, including their nested contents
    #[arg(long, conflicts_with = "paths")]
    all: bool,
}

pub(crate) async fn cmd_submodule(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &SubmoduleCommand,
) -> Result<(), CommandError> {
    let _progress = ui.progress().stage(match args {
        SubmoduleCommand::Add(_) => "Adding submodule",
        SubmoduleCommand::Load(_) => "Loading submodules",
        SubmoduleCommand::Unload(_) => "Unloading submodules",
        SubmoduleCommand::Remove(_) => "Removing submodules",
        SubmoduleCommand::List(_) => "Inspecting submodules",
    });
    let mut parent = command.workspace_helper(ui).await?;
    if owner_scope(&parent)?.is_some() {
        if let SubmoduleCommand::Add(args) = args {
            return managed_commands::add(ui, &mut parent, args).await;
        }
        if let SubmoduleCommand::Remove(args) = args {
            return managed_commands::remove(ui, &mut parent, &args.paths).await;
        }
        if let SubmoduleCommand::List(args) = args {
            return managed_commands::list(ui, &parent, args).await;
        }
        if let SubmoduleCommand::Unload(args) = args {
            return managed_commands::unload(ui, &parent, &args.paths).await;
        }
        if let SubmoduleCommand::Load(args) = args
            && let Some(revision) = &args.revision
        {
            return managed_commands::load_revision(
                ui,
                &mut parent,
                &args.paths.paths,
                revision,
                args.paths.recursive,
            )
            .await;
        }
        if let SubmoduleCommand::Load(args) = args
            && args.revision.is_none()
        {
            if args.paths.recursive
                || !managed_commands::restore_cached(&parent, &args.paths.paths).await?
            {
                managed_commands::load(ui, &parent, &args.paths.paths, args.paths.recursive)
                    .await?;
            }
            return Ok(());
        }
        return Err(user_error(
            "This submodule operation is not supported by the owner-managed repository format yet",
        ));
    }
    if !matches!(args, SubmoduleCommand::List(_)) {
        parent.check_working_copy_writable()?;
        submodule::ensure_storage(parent.workspace_root())?;
    }
    match args {
        SubmoduleCommand::Add(args) => add(ui, &mut parent, args).await,
        SubmoduleCommand::Unload(args) => unload(ui, &mut parent, &args.paths).await,
        SubmoduleCommand::Load(args) => {
            parent.check_working_copy_writable()?;
            if args.revision.is_some() && args.paths.paths.len() != 1 {
                return Err(user_error("--revision requires exactly one submodule path"));
            }
            let modules = select(&parent, &args.paths.paths)?;
            load(
                ui,
                &mut parent,
                modules,
                args.paths.recursive,
                args.revision.as_deref(),
            )
            .await
        }
        SubmoduleCommand::List(args) => {
            let modules = select(&parent, &args.paths)?;
            list(ui, &parent, modules, args.recursive, "").await
        }
        SubmoduleCommand::Remove(args) => remove(ui, &mut parent, &args.paths).await,
    }
}

struct ShallowTarget {
    root: PathBuf,
    label: String,
    pins: BTreeSet<CommitId>,
}

pub(crate) async fn shallow_submodules(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &super::shallow::ShallowArgs,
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

    let maintenance = ui.progress().stage("Processing submodule history");
    let workspace = command.load_workspace()?;
    if workspace
        .repo_loader()
        .op_heads_store()
        .get_op_heads()
        .await?
        .len()
        != 1
    {
        return Err(user_error("Shallow requires a single current operation"));
    }

    let parent = command
        .workspace_helper_readonly_from(ui, workspace)
        .await?;
    if parent.repo().loader().owner_metadata().is_some() {
        let (modules, commits) = submodule::managed_shallow::collect(
            parent.repo(),
            parent.repo_path(),
            command.settings(),
            cutoff,
            args.dry_run,
        )
        .await?;
        drop(maintenance);
        writeln!(
            ui.status(),
            "{} {commits} commits in {modules} managed submodules.",
            if args.dry_run {
                "Would remove"
            } else {
                "Removed"
            }
        )?;
        return Ok(());
    }
    let modules = select(&parent, &[])?;
    let interrupted =
        jj_lib::migration::owner::pending_repositories(parent.repo_path()).map_err(user_error)?;
    let owner_path = parent.repo_path().to_owned();
    let mut pending = vec![(parent, modules, String::new())];
    let mut targets = BTreeMap::<PathBuf, ShallowTarget>::new();
    let mut visited = BTreeSet::new();
    let mut owner_pins = BTreeMap::<PathBuf, BTreeSet<CommitId>>::new();
    let mut lifecycle_locks = Vec::new();
    let mut locked_repositories = BTreeSet::new();
    while let Some((owner, modules, prefix)) = pending.pop() {
        if modules.is_empty() || !visited.insert(owner.workspace_root().to_owned()) {
            continue;
        }

        if !owner_pins.contains_key(owner.repo_path()) {
            writeln!(
                ui.progress_status(),
                "Scanning submodule references in {}...",
                owner.workspace_root().display()
            )?;
            let mut pins = submodule::PinCollector::default();
            let history = jj_lib::shallow::collect_history(owner.repo()).await?;
            let progress =
                ui.progress()
                    .start("Scanning history", "commits", Some(history.len() as u64));
            for id in history.keys() {
                pins.collect(&owner.repo().store().get_commit(id)?.tree())
                    .await?;
                progress.advance(1);
            }
            drop(progress);
            writeln!(ui.status(), "Scanned {} commits.", history.len())?;
            owner_pins.insert(owner.repo_path().to_owned(), pins.into_pins());
        }

        for module in modules {
            let label = format!("{prefix}{}", module.path.as_internal_file_string());
            if !submodule::has_binding(owner.workspace_root(), &module.path)? {
                writeln!(ui.status(), "Skipped submodule {label}: not initialized.")?;
                continue;
            }

            let repository = submodule::repository_path(owner.workspace_root(), &module.path)?;
            if locked_repositories.insert(repository) {
                let _waiting = ui.progress().stage("Waiting for submodule lifecycle lock");
                lifecycle_locks.push(submodule::lock_binding(
                    owner.workspace_root(),
                    &module.path,
                )?);
            }
            let disk = submodule::child_path(owner.workspace_root(), &module.path)?;
            let root = if workspace_metadata_dir(&disk).is_dir() {
                disk
            } else if submodule::has_cached_working_copy(owner.workspace_root(), &module.path)? {
                submodule::working_copy_cache_path(owner.workspace_root(), &module.path)?
            } else {
                return Err(user_error(format!(
                    "Submodule {label} has storage but no available working copy"
                )));
            };
            submodule::validate_working_copy(owner.workspace_root(), &module.path, &root)?;
            let (settings, _) = command.settings_for_new_workspace(ui, &root)?;
            let workspace = command.load_workspace_at(&root, &settings)?;
            let repository = workspace.repo_path().to_owned();
            if workspace
                .repo_loader()
                .op_heads_store()
                .get_op_heads()
                .await?
                .len()
                != 1
            {
                return Err(user_error("Shallow requires a single current operation"));
            }

            let child = command
                .workspace_helper_readonly_from(ui, workspace)
                .await?;
            let target = targets.entry(repository).or_insert_with(|| ShallowTarget {
                root,
                label: label.clone(),
                pins: BTreeSet::new(),
            });
            for pin in &owner_pins[owner.repo_path()] {
                match child.repo().store().get_commit(pin) {
                    Ok(_) => {
                        target.pins.insert(pin.clone());
                    }
                    Err(jj_lib::backend::BackendError::ObjectNotFound { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }

            let modules = select(&child, &[])?;
            pending.push((child, modules, format!("{label}/")));
        }
    }

    for repository in interrupted {
        if repository != owner_path && !targets.contains_key(&repository) {
            return Err(user_error(format!(
                "Interrupted maintenance in {}. Resume from the workspace with this submodule initialized.",
                repository.display()
            )));
        }
    }
    drop(maintenance);
    for target in targets.values() {
        writeln!(ui.status(), "Submodule {}:", target.label)?;
        super::shallow::shallow_at(ui, command, args, &target.root, &target.pins, cutoff).await?;
    }
    Ok(())
}

fn select(
    parent: &WorkspaceCommandHelper,
    paths: &[String],
) -> Result<Vec<Submodule>, CommandError> {
    let modules = ModulesFile::load(parent.workspace_root())?.modules()?;
    if paths.is_empty() {
        return Ok(modules);
    }
    let selected = paths
        .iter()
        .map(|path| parent.parse_file_path(path))
        .collect::<Result<Vec<_>, _>>()?;
    for path in &selected {
        if !modules.iter().any(|module| module.path == *path) {
            return Err(user_error(format!(
                "No submodule at {}",
                parent.format_file_path(path)
            )));
        }
    }
    Ok(modules
        .into_iter()
        .filter(|module| selected.contains(&module.path))
        .collect())
}

pub(crate) async fn load_managed_paths(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &std::collections::BTreeSet<RepoPathBuf>,
) -> Result<(), CommandError> {
    managed_commands::load_selected(ui, parent, paths).await
}

pub(crate) fn owner_scope(
    parent: &WorkspaceCommandHelper,
) -> Result<Option<jj_lib::metadata::MetadataScope>, CommandError> {
    use jj_lib::metadata::ROOT;
    let Some(owner) = parent.workspace().repo_loader().owner_metadata() else {
        return Ok(None);
    };
    let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
        parent.repo_path().to_owned(),
        owner.scope(ROOT, ROOT),
    );
    let id = names
        .workspace_id(parent.working_copy().workspace_name())?
        .ok_or_else(|| user_error("Owner workspace identity is missing"))?;
    Ok(Some(owner.scope(ROOT, id)))
}

fn load_states(parent: &WorkspaceCommandHelper) -> Result<SubmoduleStates, CommandError> {
    match owner_scope(parent)? {
        Some(scope) => Ok(SubmoduleStates::load_managed(&scope)?),
        None => Ok(SubmoduleStates::load(parent.workspace_root())?),
    }
}

pub(super) async fn save_states(
    parent: &mut WorkspaceCommandHelper,
    states: &SubmoduleStates,
) -> Result<(), CommandError> {
    if let Some(scope) = owner_scope(parent)? {
        states.save_managed(&scope)?;
        return Ok(());
    }
    let root = parent.workspace_root().to_owned();
    let operation = parent.repo().op_id().clone();
    let (locked, _) = parent.start_working_copy_mutation().await?;
    states.save(&root)?;
    locked.finish(operation).await?;
    Ok(())
}

async fn unload(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let modules = select(parent, paths)?;
    let mut lifecycle_locks = Vec::new();
    // Declarations can appear in different orders in sibling workspaces.
    let mut lock_order = modules.iter().collect::<Vec<_>>();
    lock_order.sort_by(|left, right| left.name.cmp(&right.name));
    for module in lock_order {
        if submodule::has_binding(parent.workspace_root(), &module.path)? {
            lifecycle_locks.push(submodule::lock_binding(
                parent.workspace_root(),
                &module.path,
            )?);
        }
        submodule::gitlink(
            parent.repo().as_ref(),
            parent.workspace_name(),
            &module.path,
        )
        .await?
        .ok_or_else(|| {
            user_error(format!(
                "Missing gitlink for {}",
                parent.format_file_path(&module.path)
            ))
        })?;
        let disk = submodule::child_path(parent.workspace_root(), &module.path)?;
        if workspace_metadata_dir(&disk).is_dir() {
            parent.child_workspace_helper(ui, &disk).await?;
            if submodule::has_cached_working_copy(parent.workspace_root(), &module.path)? {
                return Err(user_error(format!(
                    "Submodule already has a cached working copy: {}",
                    parent.format_file_path(&module.path)
                )));
            }
        } else if disk.exists() && fs::read_dir(&disk)?.next().is_some() {
            return Err(user_error(format!(
                "Submodule directory is not empty: {}",
                disk.display()
            )));
        }
    }
    for module in modules {
        submodule::unload_working_copy(parent.workspace_root(), &module.path)?;
        writeln!(
            ui.status(),
            "Unloaded submodule {}.",
            parent.format_file_path(&module.path)
        )?;
    }
    Ok(())
}

async fn prepare_repository(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    module_path: &RepoPathBuf,
    url: &str,
) -> Result<Arc<ReadonlyRepo>, CommandError> {
    let command = parent.command_helper();
    let repository = submodule::repository_path(parent.workspace_root(), module_path)?;
    let (settings, _) =
        command.settings_for_workspace_repository(ui, parent.workspace_root(), &repository)?;
    if !repository.exists() {
        // Publish only a fully initialized repository; a crash leaves a disposable staging directory.
        let staging = repository.with_file_name("initializing");
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        let kind = git::get_git_repo(parent.repo().store())?.object_hash();
        let repo = Workspace::init_internal_git_repository(&settings, &staging, kind).await?;
        let mut tx = repo.start_transaction();
        git::add_remote(tx.repo_mut(), RemoteName::new("origin"), url, None)?;
        tx.commit("initialize submodule origin").await?;
        drop(repo);
        fs::rename(&staging, &repository)?;
    }
    // Reopen after initialization so Git's remote configuration is current.
    Ok(command
        .load_submodule_repository(&settings, &repository)?
        .load_at_head(None)
        .await?)
}

pub(super) async fn create_child(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    module_path: &RepoPathBuf,
    path: &Path,
    url: &str,
) -> Result<(WorkspaceCommandHelper, bool), CommandError> {
    create_child_at(ui, parent, module_path, path, url, None).await
}

async fn create_child_at(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    module_path: &RepoPathBuf,
    path: &Path,
    url: &str,
    target: Option<&CommitId>,
) -> Result<(WorkspaceCommandHelper, bool), CommandError> {
    if path.exists() && fs::read_dir(path)?.next().is_some() {
        return Err(user_error(format!(
            "Submodule directory is not empty: {}",
            path.display()
        )));
    }
    fs::create_dir_all(path)?;
    let mut repo = prepare_repository(ui, parent, module_path, url).await?;
    let repository = submodule::repository_path(parent.workspace_root(), module_path)?;
    let placement = submodule::binding(parent.workspace_root(), module_path)?;
    let command = parent.command_helper();
    if let Some(target) = target {
        // No live or cached files exist here. Replace the retained checkout without
        // first materializing it: its objects may no longer be available.
        if let Some(old) = repo.view().get_wc_commit_id(&placement.workspace) {
            submodule::retain_commit(repo.as_ref(), old)?;
        }
        let commit = repo.store().get_commit_async(target).await?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().add_head(&commit).await?;
        tx.repo_mut()
            .set_wc_commit(placement.workspace.clone(), target.clone())?;
        repo = tx.commit("select submodule checkout").await?;
    }
    if repo.view().get_wc_commit_id(&placement.workspace).is_none()
        && let Some(id) = &placement.checkout
    {
        let id = CommitId::try_from_hex(id)
            .ok_or_else(|| user_error("Invalid retained submodule checkout"))?;
        let commit = repo.store().get_commit_async(&id).await?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().add_head(&commit).await?;
        tx.repo_mut()
            .set_wc_commit(placement.workspace.clone(), id)?;
        repo = tx
            .commit("restore submodule workspace registration")
            .await?;
    }
    if let Some(id) = repo.view().get_wc_commit_id(&placement.workspace) {
        let commit = repo.store().get_commit_async(id).await?;
        let mut workspace = Workspace::init_recorded_workspace(
            path,
            &repository,
            &repo,
            &*jj_lib::default_backend_factories::default_working_copy_factory(),
            placement.workspace,
        )
        .await?;
        let stats = workspace
            .check_out(repo.op_id().clone(), None, &commit)
            .await
            .map_err(|err| {
                crate::command_error::user_error_with_message(
                    "Failed to restore submodule working copy",
                    err,
                )
            })?;
        if stats.skipped_files != 0 {
            return Err(user_error(
                "Stored submodule checkout was blocked by existing files",
            ));
        }
        return Ok((
            command.for_workable_repo(ui, workspace, repo)?,
            placement.initialized,
        ));
    }
    let (workspace, repo) = Workspace::init_workspace_with_existing_repo(
        path,
        &repository,
        &repo,
        &*jj_lib::default_backend_factories::default_working_copy_factory(),
        placement.workspace,
        None,
    )
    .await?;
    Ok((command.for_workable_repo(ui, workspace, repo)?, false))
}

async fn fetch(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    module_path: &RepoPathBuf,
    repo: Arc<ReadonlyRepo>,
    target: Option<&CommitId>,
) -> Result<Option<CommitId>, CommandError> {
    let repository = submodule::repository_path(parent.workspace_root(), module_path)?;
    let command = parent.command_helper();
    let (child_settings, _) =
        command.settings_for_workspace_repository(ui, parent.workspace_root(), &repository)?;
    let settings = GitSettings::from_settings(&child_settings)?;
    let options = git::GitImportOptions {
        abandon_unreachable_commits: false,
        record_synthetic_predecessors: false,
        ..load_git_import_options(ui, &settings, &child_settings.remote_settings()?)?
    };
    let mut tx = repo.start_transaction();
    let branch = {
        let mut fetch = GitFetch::new(tx.repo_mut(), settings.to_subprocess_options(), &options)?;
        fetch.fetch(
            RemoteName::new("origin"),
            &GitFetchRefExpression {
                bookmark: StringExpression::all(),
                tag: StringExpression::all(),
            },
            &mut GitSubprocessUi::new(ui),
            None,
        )?;
        fetch.import_refs().await?;
        fetch.get_default_branch(RemoteName::new("origin"))?
    };
    let default_id = branch.and_then(|branch| {
        tx.repo()
            .view()
            .get_remote_bookmark(branch.to_remote_symbol(RemoteName::new("origin")))
            .target
            .as_normal()
            .cloned()
    });
    tx.repo_mut().rebase_descendants().await?;
    let repo = tx.commit("fetch submodule").await?;
    // Preserve a successful branch fetch even if the unadvertised pin is unavailable.
    if let Some(target) = target {
        if repo.store().get_commit_async(target).await.is_err() {
            submodule::fetch_commit(
                repo.as_ref(),
                target,
                settings.to_subprocess_options(),
                &mut GitSubprocessUi::new(ui),
            )?;
        }
        let commit = repo.store().get_commit_async(target).await?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().add_head(&commit).await?;
        tx.commit("retain fetched submodule commit").await?;
    }
    Ok(default_id)
}

async fn resolve_load_revision(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    module: &Submodule,
    url: &str,
    revision: &str,
) -> Result<CommitId, CommandError> {
    let mut repo = prepare_repository(ui, parent, &module.path, url).await?;
    let id = CommitId::try_from_hex(revision)
        .filter(|id| id.as_bytes().len() == repo.store().commit_id_length());
    if let Some(id) = &id {
        if id == repo.store().root_commit_id() {
            return Err(user_error("A submodule pin must be a non-root Git commit"));
        }
        if repo.store().get_commit_async(id).await.is_ok() {
            return Ok(id.clone());
        }
    }
    fetch(ui, parent, &module.path, repo, id.as_ref()).await?;
    repo = prepare_repository(ui, parent, &module.path, url).await?;
    if let Some(id) = id {
        repo.store().get_commit_async(&id).await?;
        return Ok(id);
    }

    let origin = RemoteName::new("origin");
    let branch = if revision.starts_with("refs/tags/") {
        None
    } else {
        let name = RefName::new(revision.strip_prefix("refs/heads/").unwrap_or(revision));
        repo.view()
            .get_remote_bookmark(name.to_remote_symbol(origin))
            .target
            .as_normal()
    };
    let tag = if revision.starts_with("refs/heads/") {
        None
    } else {
        let name = RefName::new(revision.strip_prefix("refs/tags/").unwrap_or(revision));
        repo.view()
            .get_remote_tag(name.to_remote_symbol(origin))
            .target
            .as_normal()
    };
    match (branch, tag) {
        (Some(_), Some(_)) => Err(user_error(format!(
            "Ambiguous submodule revision {revision}; use refs/heads/{revision} or \
             refs/tags/{revision}"
        ))),
        (Some(id), None) | (None, Some(id)) => Ok(id.clone()),
        (None, None) => Err(user_error(format!(
            "No origin branch or tag named {revision}; alternatively specify a full Git commit ID"
        ))),
    }
}

async fn switch_loaded_revision(
    ui: &Ui,
    child: &mut WorkspaceCommandHelper,
    id: &CommitId,
) -> Result<(), CommandError> {
    let target = child.repo().store().get_commit_async(id).await?;
    Box::pin(child.maybe_snapshot(ui)).await?;
    let current = child
        .get_wc_commit_id()
        .ok_or_else(|| user_error("Submodule has no working-copy revision"))?;
    let old = child.repo().store().get_commit_async(current).await?;
    if old.id() != id {
        submodule::check_files(child.workspace_root(), &old).await?;
        submodule::retain_commit(child.repo().as_ref(), old.id())?;
    }
    let mut descendants = prepare_checkout(ui, child, Some(&old), &target, true, false).await?;
    unload_before_checkout(child, &mut descendants).await?;
    if old.id() != id {
        child.check_out_submodule(&target).await?;
    }
    finish_checkout(ui, child, descendants).await?;
    Ok(())
}

async fn rewrite_pin(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    path: &RepoPathBuf,
    target: &CommitId,
) -> Result<(), CommandError> {
    if submodule::gitlink(parent.repo().as_ref(), parent.workspace_name(), path)
        .await?
        .as_ref()
        == Some(target)
    {
        return Ok(());
    }
    let id = parent
        .get_wc_commit_id()
        .ok_or_else(|| user_error("No working-copy revision"))?;
    let commit = parent.repo().store().get_commit_async(id).await?;
    let mut tree = MergedTreeBuilder::new(commit.tree());
    tree.set_or_remove(path.clone(), Some(TreeValue::GitSubmodule(target.clone())));
    let tree = tree.write_tree().await?;
    let mut tx = parent.start_transaction();
    tx.mark_gitlink_only_update();
    tx.repo_mut()
        .rewrite_commit(&commit).await
        .set_tree(tree)
        .write()
        .await?;
    tx.finish(ui, "update submodule pin").await?;
    Ok(())
}

async fn load(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    modules: Vec<Submodule>,
    recursive: bool,
    revision: Option<&str>,
) -> Result<(), CommandError> {
    if revision.is_some() {
        let id = parent
            .get_wc_commit_id()
            .ok_or_else(|| user_error("No working-copy revision"))?;
        parent.check_rewritable([id]).await?;
    }
    if !modules.is_empty() {
        submodule::ensure_storage(parent.workspace_root())?;
    }
    let sparse = PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    for module in modules {
        if !sparse.matches(&module.path) {
            if revision.is_some() {
                return Err(user_error(
                    "Cannot load --revision for a sparse-excluded submodule",
                ));
            }
            writeln!(
                ui.status(),
                "Skipping sparse-excluded submodule {}.",
                parent.format_file_path(&module.path)
            )?;
            continue;
        }

        let url =
            submodule::resolve_url(parent.workspace_root(), parent.repo().as_ref(), &module.url)?;
        submodule::bind(parent.workspace_root(), &module, &url)?;
        let _lifecycle = submodule::lock_binding(parent.workspace_root(), &module.path)?;
        let path = submodule::child_path(parent.workspace_root(), &module.path)?;
        if workspace_metadata_dir(&path).is_dir() {
            submodule::validate_working_copy(parent.workspace_root(), &module.path, &path)?;
        }
        let explicit_target = if let Some(revision) = revision {
            submodule::gitlink(
                parent.repo().as_ref(),
                parent.workspace_name(),
                &module.path,
            )
            .await?
            .ok_or_else(|| user_error("Missing submodule gitlink"))?;
            Some(resolve_load_revision(ui, parent, &module, &url, revision).await?)
        } else {
            None
        };
        let restored = if workspace_metadata_dir(&path).exists() {
            false
        } else {
            submodule::restore_working_copy(parent.workspace_root(), &module.path)?
        };
        if !workspace_metadata_dir(&path).exists() {
            if path.exists() && fs::read_dir(&path)?.next().is_some() {
                return Err(user_error(format!(
                    "Submodule directory is not empty: {}",
                    path.display()
                )));
            }

            let target = submodule::gitlink(
                parent.repo().as_ref(),
                parent.workspace_name(),
                &module.path,
            )
            .await?
            .ok_or_else(|| {
                user_error(format!(
                    "Missing gitlink for {}",
                    parent.format_file_path(&module.path)
                ))
            })?;
            let url = submodule::resolve_url(
                parent.workspace_root(),
                parent.repo().as_ref(),
                &module.url,
            )?;
            let cache = submodule::working_copy_cache_path(parent.workspace_root(), &module.path)?;
            fs::create_dir_all(cache.parent().expect("cache has parent"))?;
            let created: Result<_, CommandError> = async {
                let repo = prepare_repository(ui, parent, &module.path, &url).await?;
                let placement = submodule::binding(parent.workspace_root(), &module.path)?;
                let desired = if let Some(id) = &explicit_target {
                    id.clone()
                } else if placement.initialized {
                    repo.view()
                        .get_wc_commit_id(&placement.workspace)
                        .cloned()
                        .or_else(|| {
                            placement
                                .checkout
                                .as_deref()
                                .and_then(CommitId::try_from_hex)
                        })
                        .unwrap_or_else(|| target.clone())
                } else {
                    target.clone()
                };
                if repo.store().get_commit_async(&desired).await.is_err() {
                    fetch(ui, parent, &module.path, repo, Some(&desired))
                        .await
                        .map_err(|err| {
                            crate::command_error::user_error_with_message(
                                format!(
                                    "Cannot load submodule {} from {} at {}; downloaded objects \
                                     are retained. Retry load after making this commit available",
                                    module.path.as_internal_file_string(),
                                    url,
                                    desired.hex()
                                ),
                                err.error,
                            )
                        })?;
                }
                // An interrupted, unpublished checkout is private to this binding.
                if cache.exists() {
                    fs::remove_dir_all(&cache)?;
                }
                let (mut child, initialized) = create_child_at(
                    ui,
                    parent,
                    &module.path,
                    &cache,
                    &url,
                    explicit_target.as_ref(),
                )
                .await?;
                if !initialized && explicit_target.is_none() {
                    let commit = child.repo().store().get_commit_async(&target).await?;
                    child.check_out_submodule(&commit).await?;
                }
                let id = child
                    .get_wc_commit_id()
                    .ok_or_else(|| user_error("Submodule has no working-copy revision"))?
                    .clone();
                let commit = child.repo().store().get_commit_async(&id).await?;
                submodule::retain_commit(child.repo().as_ref(), &id)?;
                submodule::finish_binding(
                    parent.workspace_root(),
                    &module.path,
                    child.workspace_name(),
                    &id,
                )?;
                Ok((id, commit.change_id().reverse_hex(), initialized))
            }
            .await;
            let (loaded_id, change_id, initialized) = match created {
                Ok(revision) => revision,
                Err(error) => {
                    if cache.exists() {
                        fs::remove_dir_all(&cache)?;
                    }

                    return Err(error);
                }
            };

            submodule::restore_working_copy(parent.workspace_root(), &module.path)?;
            let mut states = load_states(parent)?;
            if !initialized
                || !states
                    .modules
                    .contains_key(module.path.as_internal_file_string())
            {
                states.modules.insert(
                    module.path.as_internal_file_string().to_owned(),
                    SubmoduleState {
                        url: url.clone(),
                        checkout: Some(loaded_id.hex()),
                        recorded: Some(target.hex()),
                        observed_change: Some(change_id),
                    },
                );
            }
            save_states(parent, &states).await?;
            writeln!(
                ui.status(),
                "Loaded submodule {} at {}",
                parent.format_file_path(&module.path),
                loaded_id.hex()
            )?;
        } else if restored {
            writeln!(
                ui.status(),
                "Restored submodule {}.",
                parent.format_file_path(&module.path)
            )?;
        }

        let mut child = if explicit_target.is_some() {
            parent.child_workspace_helper(ui, &path).await?
        } else {
            parent.child_workspace_helper_readonly(ui, &path).await?
        };
        if let Some(id) = &explicit_target {
            switch_loaded_revision(ui, &mut child, id).await?;
            submodule::retain_commit(child.repo().as_ref(), id)?;
            submodule::finish_binding(
                parent.workspace_root(),
                &module.path,
                child.workspace_name(),
                id,
            )?;
            rewrite_pin(ui, parent, &module.path, id).await?;
            let mut states = load_states(parent)?;
            let commit = child.repo().store().get_commit_async(id).await?;
            states.modules.insert(
                module.path.as_internal_file_string().to_owned(),
                SubmoduleState {
                    url: url.clone(),
                    checkout: Some(id.hex()),
                    recorded: Some(id.hex()),
                    observed_change: Some(commit.change_id().reverse_hex()),
                },
            );
            save_states(parent, &states).await?;
            writeln!(
                ui.status(),
                "Updated submodule {} to {}",
                parent.format_file_path(&module.path),
                id.hex()
            )?;
        }
        let mut states = load_states(parent)?;
        if !states
            .modules
            .contains_key(module.path.as_internal_file_string())
        {
            let id = child
                .get_wc_commit_id()
                .ok_or_else(|| user_error("Submodule has no working-copy revision"))?;
            let commit = child.repo().store().get_commit_async(id).await?;
            states.modules.insert(
                module.path.as_internal_file_string().to_owned(),
                SubmoduleState {
                    url: submodule::resolve_url(
                        parent.workspace_root(),
                        parent.repo().as_ref(),
                        &module.url,
                    )?,
                    checkout: Some(id.hex()),
                    recorded: submodule::gitlink(
                        parent.repo().as_ref(),
                        parent.workspace_name(),
                        &module.path,
                    )
                    .await?
                    .map(|id| id.hex()),
                    observed_change: Some(commit.change_id().reverse_hex()),
                },
            );
            save_states(parent, &states).await?;
        }

        if recursive {
            let children = select(&child, &[])?;
            Box::pin(load(ui, &mut child, children, true, None)).await?;
        }
    }
    Ok(())
}

async fn rewrite_modules(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    file: &ModulesFile,
    changes: Vec<(RepoPathBuf, Option<CommitId>)>,
) -> Result<(), CommandError> {
    rewrite_modules_with_moves(ui, parent, file, changes, Vec::new()).await
}

async fn rewrite_modules_with_moves(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    file: &ModulesFile,
    changes: Vec<(RepoPathBuf, Option<CommitId>)>,
    moves: Vec<(PathBuf, PathBuf)>,
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let id = parent
        .get_wc_commit_id()
        .ok_or_else(|| user_error("No working-copy revision"))?
        .clone();
    parent.check_rewritable([&id]).await?;
    let commit = parent.repo().store().get_commit_async(&id).await?;
    let mut tree = MergedTreeBuilder::new(commit.tree());
    let modules_path = RepoPathBuf::from_internal_string(".gitmodules").expect("valid path");
    let bytes = file.to_bytes();
    let file_id = parent
        .repo()
        .store()
        .write_file(&modules_path, &mut bytes.as_slice())
        .await?;
    tree.set_or_remove(
        modules_path,
        Some(TreeValue::File {
            id: file_id,
            executable: false,
            copy_id: CopyId::new(vec![]),
        }),
    );
    for (path, id) in changes {
        tree.set_or_remove(
            path,
            id.map(TreeValue::GitSubmodule),
        );
    }
    let tree = tree.write_tree().await?;
    let mut tx = parent.start_transaction();
    for (source, destination) in moves {
        tx.add_owner_module_move(source, destination);
    }
    tx.repo_mut()
        .rewrite_commit(&commit)
        .await
        .set_tree(tree)
        .write()
        .await?;
    tx.finish(ui, "update submodule declarations").await?;
    Ok(())
}

async fn add(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    args: &AddArgs,
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let path = parent.parse_file_path(&args.path)?;
    submodule::validate_path(path.as_internal_file_string())?;
    let disk = submodule::child_path(parent.workspace_root(), &path)?;
    let mut file = ModulesFile::load(parent.workspace_root())?;
    let url = submodule::resolve_url(parent.workspace_root(), parent.repo().as_ref(), &args.url)?;
    // Validate the prospective declaration before performing network operations.
    file.add(&path, &args.url)?;
    let value = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No working-copy revision"))?,
        )
        .await?
        .tree()
        .path_value(&path)
        .await?;
    if !value.is_absent() {
        return Err(user_error("Submodule destination is already tracked."));
    }
    let module = Submodule {
        name: path.as_internal_file_string().to_owned(),
        path: path.clone(),
        url: args.url.clone(),
    };
    submodule::bind(parent.workspace_root(), &module, &url)?;
    let _lifecycle = submodule::lock_binding(parent.workspace_root(), &path)?;
    submodule::restore_working_copy(parent.workspace_root(), &path)?;
    let existing = workspace_metadata_dir(&disk).is_dir();
    let cache = submodule::working_copy_cache_path(parent.workspace_root(), &path)?;
    let result: Result<_, CommandError> = async {
        let mut child = if existing {
            submodule::adopt_working_copy(parent.workspace_root(), &path, &disk)?;
            parent.child_workspace_helper(ui, &disk).await?
        } else {
            let repo = prepare_repository(ui, parent, &path, &url).await?;
            let placement = submodule::binding(parent.workspace_root(), &path)?;
            let id =
                if placement.initialized {
                    None
                } else {
                    Some(fetch(ui, parent, &path, repo, None).await?.ok_or_else(|| {
                        user_error("Submodule remote has no default branch commit.")
                    })?)
                };
            if disk.exists() && fs::read_dir(&disk)?.next().is_some() {
                return Err(user_error("Submodule destination is not empty"));
            }
            if cache.exists() {
                fs::remove_dir_all(&cache)?;
            }
            let (mut child, _) = create_child(ui, parent, &path, &cache, &url).await?;
            if let Some(id) = id {
                let commit = child.repo().store().get_commit_async(&id).await?;
                child.check_out_submodule(&commit).await?;
            }
            child
        };
        child.maybe_snapshot(ui).await?;
        if child.repo().store().commit_id_length() != parent.repo().store().commit_id_length() {
            return Err(user_error(
                "Parent and submodule Git object formats must match.",
            ));
        }
        let id = child
            .get_wc_commit_id()
            .ok_or_else(|| user_error("Submodule has no working-copy revision"))?
            .clone();
        submodule::retain_commit(child.repo().as_ref(), &id)?;
        submodule::finish_binding(parent.workspace_root(), &path, child.workspace_name(), &id)?;
        if !existing {
            submodule::restore_working_copy(parent.workspace_root(), &path)?;
        }
        rewrite_modules(ui, parent, &file, vec![(path.clone(), Some(id.clone()))]).await?;
        let mut states = load_states(parent)?;
        states.modules.insert(
            path.as_internal_file_string().to_owned(),
            SubmoduleState {
                url,
                checkout: Some(id.hex()),
                recorded: Some(id.hex()),
                observed_change: Some(
                    child
                        .repo()
                        .store()
                        .get_commit_async(&id)
                        .await?
                        .change_id()
                        .reverse_hex(),
                ),
            },
        );
        save_states(parent, &states).await?;
        Ok(())
    }
    .await;
    if result.is_err()
        && !existing
        && cache.exists()
        && !submodule::binding(parent.workspace_root(), &path)?.initialized
    {
        fs::remove_dir_all(&cache)?;
    }
    if result.is_err() && !existing && workspace_metadata_dir(&disk).is_dir() {
        // Only a failed newly-created clone can be removed, never an adopted repository.
        if submodule::gitlink(parent.repo().as_ref(), parent.workspace_name(), &path)
            .await?
            .is_none()
        {
            fs::remove_dir_all(&disk)?;
        }
    }
    result
}

async fn list(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    modules: Vec<Submodule>,
    recursive: bool,
    prefix: &str,
) -> Result<(), CommandError> {
    let states = load_states(parent)?;
    for module in modules {
        let display = format!("{prefix}{}", module.path.as_internal_file_string());
        let target = submodule::gitlink(
            parent.repo().as_ref(),
            parent.workspace_name(),
            &module.path,
        )
        .await;
        let expected = target
            .as_ref()
            .ok()
            .and_then(|id| id.as_ref())
            .map(|id| id.hex())
            .unwrap_or_else(|| "-".into());
        let disk = submodule::child_path(parent.workspace_root(), &module.path)?;
        let state = states.modules.get(module.path.as_internal_file_string());
        let child = if workspace_metadata_dir(&disk).is_dir() {
            Some(parent.child_workspace_helper_readonly(ui, &disk).await?)
        } else {
            None
        };
        let actual = child
            .as_ref()
            .and_then(|child| child.get_wc_commit_id())
            .map(|id| id.hex())
            .unwrap_or_else(|| "-".into());
        let target_commit = if let Some(child) = &child
            && let Ok(Some(id)) = &target
        {
            child.repo().store().get_commit_async(id).await.ok()
        } else {
            None
        };
        let actual_commit = if let Some(child) = &child
            && let Some(id) = child.get_wc_commit_id()
        {
            Some(child.repo().store().get_commit_async(id).await?)
        } else {
            None
        };
        let cached = submodule::has_cached_working_copy(parent.workspace_root(), &module.path)?;
        let child_conflicted = if let Some(child) = &child
            && let Some(id) = child.get_wc_commit_id()
        {
            child
                .repo()
                .store()
                .get_commit_async(id)
                .await?
                .has_conflict()
        } else {
            false
        };
        let label = if target.is_err() || child_conflicted {
            "conflicted"
        } else if child.is_none() && cached {
            "unloaded"
        } else if state.is_none() {
            "uninitialized"
        } else if state.is_some_and(|state| state.checkout.is_none()) || child.is_none() {
            "not-checked-out"
        } else if state.and_then(|state| state.recorded.as_ref()) != Some(&expected) {
            "different"
        } else if expected != actual
            || state.and_then(|state| state.checkout.as_ref()) != Some(&actual)
        {
            "local-work"
        } else {
            "synced"
        };
        {
            let mut output = ui.stdout_formatter().into_labeled("submodule");
            write!(output.labeled("status").labeled(label), "{label}")?;
            write!(output, " ")?;
            write!(output.labeled("path"), "{display}")?;
            write!(output, " ")?;
            let revision_template = child
                .as_ref()
                .map(|child| {
                    child.parse_commit_template(
                        ui,
                        "format_short_change_id_with_change_offset(self) ++ \" \" ++ \
                         format_short_commit_id(commit_id)",
                    )
                })
                .transpose()?;
            if let Some(template) = &revision_template
                && let Some(commit) = &target_commit
            {
                template.format(commit, &mut **output)?;
            } else {
                write!(output.labeled("change_id"), "-")?;
                write!(output, " ")?;
                write!(output.labeled("commit_id"), "{expected}")?;
            }

            write!(output, " ")?;
            if let Some(template) = &revision_template
                && let Some(commit) = &actual_commit
            {
                template.format(commit, *output.labeled("working_copy"))?;
            } else {
                write!(output.labeled("working_copy").labeled("change_id"), "-")?;
                write!(output, " ")?;
                write!(
                    output.labeled("working_copy").labeled("commit_id"),
                    "{actual}"
                )?;
            }

            writeln!(output)?;
        }
        if recursive && let Some(child) = child {
            let children = select(&child, &[])?;
            Box::pin(list(ui, &child, children, true, &format!("{display}/"))).await?;
        }
    }
    Ok(())
}

async fn check_stored_binding(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    path: &RepoPathBuf,
) -> Result<(), CommandError> {
    if !submodule::has_binding(parent.workspace_root(), path)? {
        return Ok(());
    }
    let repository = submodule::repository_path(parent.workspace_root(), path)?;
    if !repository.exists() {
        return Ok(());
    }
    let placement = submodule::binding(parent.workspace_root(), path)?;
    let command = parent.command_helper();
    let (settings, _) =
        command.settings_for_workspace_repository(ui, parent.workspace_root(), &repository)?;
    let repo = command
        .load_submodule_repository(&settings, &repository)?
        .load_at_head(None)
        .await?;
    if let Some(id) = repo.view().get_wc_commit_id(&placement.workspace) {
        submodule::check_published(repo.as_ref(), id).await?;
    }
    Ok(())
}

async fn check_clean(ui: &Ui, child: &mut WorkspaceCommandHelper) -> Result<(), CommandError> {
    Box::pin(child.maybe_snapshot(ui)).await?;
    let commit = child
        .repo()
        .store()
        .get_commit_async(
            child
                .get_wc_commit_id()
                .ok_or_else(|| user_error("Submodule has no working-copy revision"))?,
        )
        .await?;
    submodule::check_files(child.workspace_root(), &commit).await?;
    submodule::check_published(child.repo().as_ref(), commit.id()).await?;
    for module in select(child, &[])? {
        let disk = submodule::child_path(child.workspace_root(), &module.path)?;
        if workspace_metadata_dir(&disk).is_dir() {
            let mut nested = child.child_workspace_helper(ui, &disk).await?;
            Box::pin(check_clean(ui, &mut nested)).await?;
        } else if !disk.exists() || fs::read_dir(&disk)?.next().is_none() {
            check_stored_binding(ui, child, &module.path).await?;
        } else if disk.exists() && fs::read_dir(&disk)?.next().is_some() {
            return Err(user_error(format!(
                "Unmanaged submodule contents at {}",
                disk.display()
            )));
        }
    }
    for cache in submodule::cached_working_copies(child.workspace_root())? {
        let mut nested = child.child_workspace_helper(ui, &cache).await?;
        Box::pin(check_clean(ui, &mut nested)).await?;
    }
    Ok(())
}

async fn remove(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let modules = select(parent, paths)?;
    let mut file = ModulesFile::load(parent.workspace_root())?;
    let mut states = load_states(parent)?;
    let mut lifecycle_locks = Vec::new();
    let mut lock_order = modules.iter().collect::<Vec<_>>();
    lock_order.sort_by(|left, right| left.name.cmp(&right.name));
    for module in lock_order {
        if !submodule::has_binding(parent.workspace_root(), &module.path)? {
            let url = submodule::resolve_url(
                parent.workspace_root(),
                parent.repo().as_ref(),
                &module.url,
            )?;
            submodule::bind(parent.workspace_root(), module, &url)?;
        }
        lifecycle_locks.push(submodule::lock_binding(
            parent.workspace_root(),
            &module.path,
        )?);
        let disk = submodule::child_path(parent.workspace_root(), &module.path)?;
        if workspace_metadata_dir(&disk).is_dir() {
            submodule::validate_working_copy(parent.workspace_root(), &module.path, &disk)?;
        }
        let cached = submodule::has_cached_working_copy(parent.workspace_root(), &module.path)?;
        let mut repositories = Vec::new();
        if workspace_metadata_dir(&disk).is_dir() {
            repositories.push(disk.clone());
        }
        if cached {
            repositories.push(submodule::working_copy_cache_path(
                parent.workspace_root(),
                &module.path,
            )?);
        }
        if repositories.is_empty() {
            check_stored_binding(ui, parent, &module.path).await?;
        }
        for repository in repositories {
            let mut child = parent.child_workspace_helper(ui, &repository).await?;
            check_clean(ui, &mut child).await?;
        }
        if !workspace_metadata_dir(&disk).is_dir()
            && disk.exists()
            && fs::read_dir(&disk)?.next().is_some()
        {
            return Err(user_error(format!(
                "Submodule directory is not empty: {}",
                disk.display()
            )));
        }
        file.remove(&module.name);
        states.modules.remove(module.path.as_internal_file_string());
    }
    rewrite_modules(
        ui,
        parent,
        &file,
        modules
            .iter()
            .map(|module| (module.path.clone(), None))
            .collect(),
    )
    .await?;
    save_states(parent, &states).await?;
    for module in modules {
        let disk = submodule::child_path(parent.workspace_root(), &module.path)?;
        let cache = submodule::working_copy_cache_path(parent.workspace_root(), &module.path)?;
        for root in [&disk, &cache] {
            if workspace_metadata_dir(root).is_dir() {
                let child = parent.child_workspace_helper_readonly(ui, root).await?;
                detach_workspaces(ui, parent, &child).await?;
            }
            if root.exists() {
                fs::remove_dir_all(root)?;
            }
        }
        detach_binding(ui, parent, &module.path).await?;
    }
    Ok(())
}

/// Detaches only workspaces whose files are being removed, retaining their commits.
async fn detach_workspaces(
    ui: &Ui,
    owner: &WorkspaceCommandHelper,
    child: &WorkspaceCommandHelper,
) -> Result<(), CommandError> {
    for module in select(child, &[])? {
        let disk = submodule::child_path(child.workspace_root(), &module.path)?;
        if workspace_metadata_dir(&disk).is_dir() {
            let nested = child.child_workspace_helper_readonly(ui, &disk).await?;
            Box::pin(detach_workspaces(ui, child, &nested)).await?;
        }
    }
    for cache in submodule::cached_working_copies(child.workspace_root())? {
        let nested = child.child_workspace_helper_readonly(ui, &cache).await?;
        Box::pin(detach_workspaces(ui, child, &nested)).await?;
        fs::remove_dir_all(&cache)?;
    }
    let repo = child.workspace().repo_loader().load_at_head(None).await?;
    if let Some(id) = repo.view().get_wc_commit_id(child.workspace_name()) {
        submodule::retain_commit(repo.as_ref(), id)?;
        submodule::finish_workspace_binding(
            owner.workspace_root(),
            child.repo_path(),
            child.workspace_name(),
            id,
        )?;
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .remove_workspace(child.workspace_name())
            .await?;
        tx.commit("remove submodule workspace").await?;
    }
    Ok(())
}

async fn detach_binding(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    path: &RepoPathBuf,
) -> Result<(), CommandError> {
    let repository = submodule::repository_path(parent.workspace_root(), path)?;
    if !repository.exists() {
        return Ok(());
    }
    let placement = submodule::binding(parent.workspace_root(), path)?;
    let command = parent.command_helper();
    let (settings, _) =
        command.settings_for_workspace_repository(ui, parent.workspace_root(), &repository)?;
    let repo = command
        .load_submodule_repository(&settings, &repository)?
        .load_at_head(None)
        .await?;
    if let Some(id) = repo.view().get_wc_commit_id(&placement.workspace) {
        submodule::retain_commit(repo.as_ref(), id)?;
        submodule::finish_binding(parent.workspace_root(), path, &placement.workspace, id)?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().remove_workspace(&placement.workspace).await?;
        tx.commit("remove submodule workspace").await?;
    }
    Ok(())
}

pub(crate) struct SubmoduleObservation {
    pub path: RepoPathBuf,
    pub expected: CommitId,
    pub actual: CommitId,
    pub change_id: String,
}

pub(crate) struct SubmoduleCheckout {
    owner: Option<managed_commands::ManagedCheckout>,
    states: SubmoduleStates,
    loaded: Vec<LoadedSubmoduleCheckout>,
    unload: Vec<RepoPathBuf>,
    states_changed: bool,
}

impl SubmoduleCheckout {
    pub(crate) fn extend_owner_updates(
        &mut self,
        moves: Vec<(PathBuf, PathBuf)>,
        targets: Vec<(jj_lib::metadata::Identity, CommitId)>,
    ) {
        let owner = self
            .owner
            .get_or_insert_with(managed_commands::ManagedCheckout::default);
        owner.moves.extend(moves);
        owner.targets.extend(targets);
    }
}

struct LoadedSubmoduleCheckout {
    path: RepoPathBuf,
    child: WorkspaceCommandHelper,
    target: Commit,
    descendants: SubmoduleCheckout,
}

/// Reads declarations from the selected tree rather than the current working files.
async fn recorded_modules(
    parent: &WorkspaceCommandHelper,
    commit: &Commit,
) -> Result<Option<Vec<Submodule>>, CommandError> {
    use futures::AsyncReadExt as _;
    let path = RepoPathBuf::from_internal_string(".gitmodules").expect("valid path");
    let value = commit.tree().path_value(&path).await?;
    if value.as_resolved().is_none() {
        return Ok(None);
    }
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        return Ok(Some(Vec::new()));
    };
    let mut bytes = Vec::new();
    parent
        .repo()
        .store()
        .read_file(&path, id)
        .await?
        .read_to_end(&mut bytes)
        .await?;
    if parent.command_helper().is_bundle_sync() {
        Ok(Some(ModulesFile::discover(&bytes)))
    } else {
        Ok(Some(ModulesFile::parse(&bytes)?.modules()?))
    }
}

pub(crate) fn prepare_checkout<'a>(
    ui: &'a Ui,
    parent: &'a WorkspaceCommandHelper,
    old: Option<&'a Commit>,
    new: &'a Commit,
    force: bool,
    restore_cached: bool,
) -> futures::future::LocalBoxFuture<'a, Result<SubmoduleCheckout, CommandError>> {
    Box::pin(async move {
        if owner_scope(parent)?.is_some()
            && !force
            && old.is_some_and(|old| {
                old.tree().tree_ids_and_labels() == new.tree().tree_ids_and_labels()
            })
        {
            return Ok(SubmoduleCheckout {
                owner: None,
                states: load_states(parent)?,
                loaded: Vec::new(),
                unload: Vec::new(),
                states_changed: false,
            });
        }
        if owner_scope(parent)?.is_some() {
            return managed_commands::prepare_checkout(ui, parent, old, new, force, restore_cached)
                .await;
        }
        if !load_states(parent)?.modules.is_empty() {
            submodule::ensure_storage(parent.workspace_root())?;
        }
        let mut checkout = SubmoduleCheckout {
            owner: None,
            states: load_states(parent)?,
            loaded: Vec::new(),
            unload: Vec::new(),
            states_changed: false,
        };
        let new_modules = recorded_modules(parent, new).await?;
        let declarations = new_modules.as_ref().map(|modules| {
            modules
                .iter()
                .map(|module| (&module.path, module))
                .collect::<BTreeMap<_, _>>()
        });
        let bindings = if new_modules.is_some() && !checkout.states.modules.is_empty() {
            Some(submodule::SubmoduleBindings::load(
                parent.workspace_root(),
                &checkout.states,
            )?)
        } else {
            None
        };
        let mut resolved_urls = BTreeMap::new();
        let sparse = PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
        for (path, mut state) in &mut checkout.states.modules {
            let path = submodule::validate_path(path)?;
            if !sparse.matches(&path) {
                continue;
            }

            let disk = submodule::child_path(parent.workspace_root(), &path)?;
            if !workspace_metadata_dir(&disk).is_dir() {
                continue;
            }

            if let Some(modules) = &declarations {
                let declaration = modules.get(&path);
                let matches = if let Some(module) = declaration {
                    let url = match resolved_urls.entry(module.url.clone()) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(submodule::resolve_url(
                            parent.workspace_root(),
                            parent.repo().as_ref(),
                            &module.url,
                        )?),
                    };
                    bindings
                        .as_ref()
                        .expect("nonempty state loaded its bindings")
                        .matches_declaration(module, url)?
                } else {
                    false
                };
                if !matches {
                    if submodule::has_cached_working_copy(parent.workspace_root(), &path)? {
                        return Err(user_error("Submodule already has a cached working copy"));
                    }
                    checkout.unload.push(path);
                    continue;
                }
            }
            let value = new.tree().path_value(&path).await?;
            if !force
                && let Some(old) = old
                && old.tree().path_value(&path).await? == value
            {
                continue;
            }

            let Some(target) = value.as_normal().and_then(|value| match value {
                TreeValue::GitSubmodule(id) => Some(id),
                _ => None,
            }) else {
                if value.as_resolved().is_some() {
                    // Cache removed children before the owner's checkout can replace the path.
                    if submodule::has_cached_working_copy(parent.workspace_root(), &path)? {
                        return Err(user_error(format!(
                            "Submodule already has a cached working copy: {}",
                            parent.format_file_path(&path)
                        )));
                    }

                    parent.child_workspace_helper_readonly(ui, &disk).await?;
                    checkout.unload.push(path);
                }

                continue;
            };
            submodule::validate_working_copy(parent.workspace_root(), &path, &disk)?;
            // The owner snapshot already captured these files, including nested
            // children. A new owner change with the same pin needs no checkout.
            if parent.snapshotted_submodule(&path) == Some(target) {
                let target = target.hex();
                if state.checkout.as_ref() != Some(&target)
                    || state.recorded.as_ref() != Some(&target)
                {
                    state.checkout = Some(target.clone());
                    state.recorded = Some(target);
                    checkout.states_changed = true;
                }
                continue;
            }
            let mut child = parent.child_workspace_helper(ui, &disk).await?;
            let target = child
                .repo()
                .store()
                .get_commit_async(target)
                .await
                .map_err(|err| {
                    user_error(format!(
                        "Cannot check out submodule {} at {}: {err}",
                        parent.format_file_path(&path),
                        target.hex()
                    ))
                    .hinted(
                        "Fetch the recorded commit inside the submodule, then retry the parent \
                         checkout.",
                    )
                })?;
            // Save local files before switching to a different recorded pin.
            #[cfg(feature = "watchman")]
            snapshot::snapshot_before_checkout(parent, ui, &path, &mut child).await?;
            #[cfg(not(feature = "watchman"))]
            child.maybe_snapshot(ui).await?;
            let current = child
                .get_wc_commit_id()
                .ok_or_else(|| user_error("Submodule has no working-copy revision"))?;
            let old_child = child.repo().store().get_commit_async(current).await?;
            if old_child.id() != target.id() {
                submodule::check_files(&disk, &old_child).await?;
                submodule::retain_commit(child.repo().as_ref(), old_child.id())?;
            }

            let descendants =
                prepare_checkout(ui, &child, Some(&old_child), &target, true, restore_cached)
                    .await?;
            state.checkout = Some(target.id().hex());
            state.recorded = Some(target.id().hex());
            state.observed_change = Some(target.change_id().reverse_hex());
            checkout.loaded.push(LoadedSubmoduleCheckout {
                path,
                child,
                target,
                descendants,
            });
        }
        Ok(checkout)
    })
}

/// Caches loaded children whose paths disappear or become ordinary files.
pub(crate) async fn unload_before_checkout(
    parent: &WorkspaceCommandHelper,
    checkout: &mut SubmoduleCheckout,
) -> Result<(), CommandError> {
    if let Some(owner) = &mut checkout.owner {
        if checkout.states_changed {
            checkout
                .states
                .save_managed(&owner_scope(parent)?.unwrap())?;
        }
        owner.prepare(parent).await?;
    }
    for path in &checkout.unload {
        submodule::unload_working_copy(parent.workspace_root(), path)?;
    }
    Ok(())
}

/// Aligns already loaded children and records their new checkout baselines.
pub(crate) fn finish_checkout<'a>(
    ui: &'a Ui,
    parent: &'a mut WorkspaceCommandHelper,
    checkout: SubmoduleCheckout,
) -> futures::future::LocalBoxFuture<'a, Result<(), CommandError>> {
    Box::pin(async move {
        let changed =
            checkout.states_changed || !checkout.loaded.is_empty() || !checkout.unload.is_empty();
        for mut loaded in checkout.loaded {
            unload_before_checkout(&loaded.child, &mut loaded.descendants).await?;
            if loaded.child.get_wc_commit_id() != Some(loaded.target.id()) {
                loaded.child.check_out_submodule(&loaded.target).await?;
                submodule::retain_commit(loaded.child.repo().as_ref(), loaded.target.id())?;
                writeln!(
                    ui.status(),
                    "Checked out submodule {} at {}",
                    parent.format_file_path(&loaded.path),
                    loaded.target.id().hex()
                )?;
            }

            finish_checkout(ui, &mut loaded.child, loaded.descendants).await?;
        }
        if changed && checkout.owner.is_none() {
            save_states(parent, &checkout.states).await?;
        }
        if let Some(owner) = checkout.owner {
            owner.finish(ui, parent.settings()).await?;
        }
        parent.clear_snapshotted_submodules();
        Ok(())
    })
}

/// Loaded children selected by the owner's sparse patterns and declarations.
pub(crate) struct SubmoduleObservationTask {
    states: SubmoduleStates,
    candidates: Vec<(Submodule, PathBuf, CommitId)>,
    managed: Option<submodule::managed::ManagedModules>,
}

#[cfg(feature = "watchman")]
impl SubmoduleObservationTask {
    pub(crate) fn requires_shared_watchman_query(&self) -> bool {
        self.managed.is_none() || !self.states.modules.is_empty()
    }
}

/// Selects only already loaded children; never initializes or fetches a child.
pub(crate) async fn prepare_submodule_observation(
    parent: &WorkspaceCommandHelper,
) -> Result<SubmoduleObservationTask, CommandError> {
    let states = load_states(parent)?;
    let managed = match owner_scope(parent)? {
        Some(scope) => Some(submodule::managed::ManagedModules::new(
            parent.repo_path().to_owned(),
            scope.workspace_id(),
            parent
                .workspace()
                .repo_loader()
                .owner_metadata()
                .unwrap()
                .clone(),
        )),
        None => None,
    };
    let mut task = SubmoduleObservationTask {
        states,
        candidates: Vec::new(),
        managed,
    };
    if task.states.modules.is_empty()
        || parent.get_wc_commit_id().is_none()
        || parent.command_helper().global_args().no_integrate_operation
    {
        return Ok(task);
    }

    let commit = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No working-copy revision"))?,
        )
        .await?;
    let modules_path = RepoPathBuf::from_internal_string(".gitmodules").expect("valid path");
    if commit
        .tree()
        .path_value(&modules_path)
        .await?
        .as_resolved()
        .is_none()
    {
        return Ok(task);
    }

    let sparse = PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    let bindings = task
        .managed
        .is_none()
        .then(|| submodule::SubmoduleBindings::load(parent.workspace_root(), &task.states))
        .transpose()?;
    let placements = task
        .managed
        .as_ref()
        .map(|modules| modules.placements(jj_lib::metadata::ROOT))
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let mut present = Vec::new();
    let mut managed_ids = Vec::new();
    let syncing = parent.command_helper().is_bundle_sync();
    let modules = if syncing {
        ModulesFile::discover_in(parent.workspace_root())?
    } else {
        ModulesFile::load(parent.workspace_root())?.modules()?
    };
    for module in modules {
        let Some(state) = task
            .states
            .modules
            .get(module.path.as_internal_file_string())
        else {
            continue;
        };
        if state.checkout.is_none() || !sparse.matches(&module.path) {
            continue;
        }
        // Cached checkout IDs survive unload; only a present workspace is loaded.
        let disk = parent
            .workspace_root()
            .join(module.path.as_internal_file_string());
        let managed_id = if task.managed.is_some() {
            let Some(id) = placements.get(&module.path) else {
                continue;
            };
            if !disk.is_dir() {
                continue;
            }
            managed_ids.push(*id);
            Some(*id)
        } else {
            if !workspace_metadata_dir(&disk).is_dir() {
                continue;
            }
            None
        };
        present.push((module, managed_id));
    }

    // Establish load state in one bounded projection before resolving sources.
    let checkouts = task
        .managed
        .as_ref()
        .map(|registry| registry.project_records(&managed_ids, &[("module-checkout", b"")], &[]))
        .transpose()
        .map_err(|err| {
            crate::command_error::user_error_with_message("Failed to read managed module", err)
        })?
        .unwrap_or_default();
    let mut resolved_urls = BTreeMap::new();
    for (module, managed_id) in present {
        if let Some(id) = managed_id {
            let Some(checkout) = checkouts
                .get(&id)
                .and_then(|projection| projection.values.first())
                .and_then(Option::as_deref)
            else {
                continue;
            };
            if submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit_from_record(
                checkout,
            )
            .map_err(|err| {
                crate::command_error::user_error_with_message("Failed to read managed module", err)
            })?
            .is_none()
            {
                continue;
            }
        }
        let url = match resolved_urls.entry(module.url.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => match submodule::resolve_url(
                parent.workspace_root(),
                parent.repo().as_ref(),
                &module.url,
            ) {
                Ok(url) => entry.insert(url),
                Err(_) if syncing => continue,
                Err(err) => return Err(err.into()),
            },
        };
        let disk = submodule::child_path(parent.workspace_root(), &module.path)?;
        if let Some(registry) = &task.managed {
            let Some(identity) = registry.find(jj_lib::metadata::ROOT, &module.name, url)? else {
                continue;
            };
            if placements.get(&module.path) != Some(&identity.id) {
                continue;
            }
        } else if let Some(bindings) = &bindings {
            if !bindings.matches_declaration(&module, url)? {
                continue;
            }
            bindings.validated_repository(&module.path, &disk)?;
        }
        let Ok(value) = commit.tree().path_value(&module.path).await else {
            continue;
        };
        let Some(Some(TreeValue::GitSubmodule(expected))) = value.as_resolved() else {
            continue;
        };
        if expected == parent.repo().store().root_commit_id() {
            continue;
        }
        task.candidates.push((module, disk, expected.clone()));
    }
    Ok(task)
}

/// Snapshots child files recursively before accepting their current commit IDs.
pub(crate) fn finish_submodule_observation<'a>(
    task: SubmoduleObservationTask,
    ui: &'a Ui,
    parent: &'a WorkspaceCommandHelper,
) -> futures::future::LocalBoxFuture<
    'a,
    Result<(Vec<SubmoduleObservation>, SubmoduleStates), CommandError>,
> {
    Box::pin(async move {
        if let Some(registry) = task.managed {
            let observations =
                managed_snapshot::observe_all(parent, ui, &registry, task.candidates).await?;
            return Ok((observations, task.states));
        }
        #[cfg(feature = "watchman")]
        let observations = snapshot::observe_all(parent, ui, task.candidates).await?;
        #[cfg(not(feature = "watchman"))]
        let observations = {
            let mut observations = Vec::new();
            for (module, disk, expected) in task.candidates {
                let command = parent.command_helper();
                let (settings, _) = command.settings_for_new_workspace(ui, &disk)?;
                let workspace = command.load_workspace_at(&disk, &settings)?;
                let env = command.workspace_environment(ui, &workspace)?;
                let mut child = parent
                    .child_workspace_helper_from_workspace(ui, &disk, workspace, env, None, true)
                    .await
                    .map_err(|err| {
                        let mut contextual = CommandError::with_message(
                            err.kind,
                            format!("Failed to load submodule repository {}", disk.display()),
                            err.error,
                        );
                        contextual.hints = err.hints;
                        contextual
                    })?;
                child.maybe_snapshot(ui).await?;
                let Some(actual) = child.get_wc_commit_id() else {
                    continue;
                };
                let commit = child.repo().store().get_commit_async(actual).await?;
                if actual != &expected {
                    submodule::retain_commit(child.repo().as_ref(), actual)?;
                }
                observations.push(SubmoduleObservation {
                    path: module.path,
                    expected,
                    actual: actual.clone(),
                    change_id: commit.change_id().reverse_hex(),
                });
            }
            observations
        };
        Ok((observations, task.states))
    })
}
