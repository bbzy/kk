// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Module lifecycle operations coordinated by the main repository.

use std::path::PathBuf;

use jj_lib::backend::BackendError;
use jj_lib::backend::CommitId;
use jj_lib::metadata::Identity;
use jj_lib::metadata::ROOT;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::submodule::managed::ManagedModules;
use jj_lib::submodule::managed_filesystem::ManagedFilesystem;
use jj_lib::submodule::managed_remote::ManagedModuleRemote;
use jj_lib::submodule::managed_state::CheckoutState;
use jj_lib::submodule::managed_state::DirectoryState;
use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

#[cfg(feature = "watchman")]
use super::managed_snapshot::CheckoutCoverage;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::formatter::FormatterExt as _;
use crate::ui::Ui;

mod add;
mod checkout;
mod diagnostics;
mod list;
mod load;
mod remove;
mod selection;
mod unload;

pub(super) use add::add;
pub(super) use checkout::prepare_checkout;
use checkout::prepare_nested_checkout;
pub(crate) use checkout::protect_gitlinks;
use diagnostics::report_skipped_checkouts;
pub(super) use list::list;
pub(super) use load::load;
pub(super) use load::load_revision;
pub(super) use load::load_selected;
pub(super) use load::restore_cached;
use remove::check_clean_module_files;
pub(super) use remove::remove;
use selection::select_retained_paths;
pub(super) use unload::unload;

#[derive(Default)]
pub(super) struct ManagedCheckout {
    pub(super) targets: Vec<(jj_lib::metadata::Identity, jj_lib::backend::CommitId)>,
    pub(super) moves: Vec<(PathBuf, PathBuf)>,
    missing_pins: Vec<(PathBuf, CommitId)>,
    #[cfg(feature = "watchman")]
    coverage: CheckoutCoverage,
    update: Option<jj_lib::submodule::managed_update::ManagedModuleUpdate>,
    temporary_directories: Vec<tempfile::TempDir>,
}

impl ManagedCheckout {
    fn stage_missing_pin(
        &mut self,
        parent: &WorkspaceCommandHelper,
        registry: &ManagedModules,
        id: Identity,
        logical: &std::path::Path,
        loaded_directory: Option<&std::path::Path>,
        target: &CommitId,
    ) -> Result<(), CommandError> {
        let root = parent.workspace_root();
        let path = logical.strip_prefix(root).map_err(std::io::Error::other)?;
        if let Some(directory) = loaded_directory {
            let mut pending = vec![(id, directory.to_owned())];
            let mut clearing = Vec::new();
            while let Some((id, directory)) = pending.pop() {
                ManagedModuleWorkingCopy::check_directory(&directory)?;
                let store = registry
                    .load_store(id, parent.settings())
                    .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
                clearing.push((id, store.root_commit_id().clone()));
                for (path, child) in registry.placements(id)? {
                    if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(child))
                        .map_err(|err| {
                            user_error_with_message("Failed to read module checkout", err)
                        })?
                        .is_some()
                    {
                        let directory = jj_lib::submodule::child_path(&directory, &path)?;
                        if directory.is_dir() {
                            pending.push((child, directory));
                        } else {
                            ManagedModuleWorkingCopy::set_loaded(&registry.scope(child), false)
                                .map_err(|err| {
                                    user_error_with_message("Failed to stage module unload", err)
                                })?;
                        }
                    }
                }
            }
            // Clear descendants before checkout removes their empty gitlink directories.
            self.targets.extend(clearing.into_iter().rev());
        }
        self.missing_pins.push((path.to_owned(), target.clone()));
        Ok(())
    }

    pub(super) async fn prepare(
        &mut self,
        parent: &WorkspaceCommandHelper,
    ) -> Result<(), CommandError> {
        let scope = super::owner_scope(parent)?.unwrap();
        let owner = parent
            .workspace()
            .repo_loader()
            .owner_metadata()
            .unwrap()
            .clone();
        let mut update = jj_lib::submodule::managed_update::ManagedModuleUpdate::lock(
            parent.workspace_root(),
            parent.repo_path().to_owned(),
            scope.workspace_id(),
            owner.clone(),
        )?;
        let commit = parent
            .repo()
            .store()
            .get_commit_async(
                parent
                    .get_wc_commit_id()
                    .ok_or_else(|| user_error("No working-copy revision"))?,
            )
            .await?;
        update.stage_moves(&self.moves)?;
        let prepared = update
            .prepare_owner(
                &self.targets,
                parent.settings(),
                parent.repo().loader(),
                &commit,
                parent.repo().op_id(),
            )
            .await;
        if prepared.is_ok()
            || owner
                .pending_preparation()
                .map(|pending| pending.is_some())
                .unwrap_or(true)
        {
            for temporary in self.temporary_directories.drain(..) {
                let _retained_path = temporary.keep();
            }
        }
        prepared?;
        update.move_directories()?;
        self.update = Some(update);
        Ok(())
    }

    pub(super) async fn finish(
        self,
        ui: &Ui,
        settings: &jj_lib::settings::UserSettings,
    ) -> Result<(), CommandError> {
        let mut update = self
            .update
            .ok_or_else(|| user_error("Owner checkout was not prepared"))?;
        let skipped = update.apply(settings).await?;
        #[cfg(feature = "watchman")]
        self.coverage.publish(&update);
        update.publish()?;
        report_skipped_checkouts(ui, skipped)?;
        for (path, target) in self.missing_pins {
            let target = target.hex();
            writeln!(
                ui.warning_default(),
                "Left submodule {} unloaded because commit {target} is missing locally.",
                path.display(),
            )?;
            writeln!(
                ui.hint_default(),
                "From the workspace root, run kk submodule load --revision {target} -- {}",
                crate::cli_util::shell_quote(&path.to_string_lossy()),
            )?;
        }
        Ok(())
    }
}

pub(crate) fn registry(parent: &WorkspaceCommandHelper) -> Result<ManagedModules, CommandError> {
    let scope =
        super::owner_scope(parent)?.ok_or_else(|| user_error("Owner metadata is missing"))?;
    Ok(ManagedModules::new(
        parent.repo_path().to_owned(),
        scope.workspace_id(),
        parent
            .workspace()
            .repo_loader()
            .owner_metadata()
            .unwrap()
            .clone(),
    ))
}

fn check_declaration(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    module: &jj_lib::submodule::Submodule,
    id: jj_lib::metadata::Identity,
) -> Result<(), CommandError> {
    let url = jj_lib::submodule::resolve_url(
        parent.workspace_root(),
        parent.repo().as_ref(),
        &module.url,
    )?;
    if registry
        .find(ROOT, &module.name, &url)?
        .is_none_or(|binding| binding.id != id)
    {
        return Err(user_error(format!(
            "Module source changed at {}",
            parent.format_file_path(&module.path)
        )));
    }
    Ok(())
}

fn internal_path_error(err: std::path::StripPrefixError) -> CommandError {
    user_error_with_message("Module directory is outside its owner workspace", err)
}

pub(crate) async fn modules_in_commit(
    commit: &jj_lib::commit::Commit,
) -> Result<Vec<jj_lib::submodule::Submodule>, CommandError> {
    let bytes = module_declarations(commit).await?;
    Ok(jj_lib::submodule::ModulesFile::parse(&bytes)?.modules()?)
}

/// Automatic checkout considers only unambiguous bindings to actual gitlinks.
pub(crate) async fn discover_in_commit(
    commit: &jj_lib::commit::Commit,
    directory: &std::path::Path,
) -> Result<Vec<jj_lib::submodule::Submodule>, CommandError> {
    let bytes = module_declarations(commit).await?;
    let mut modules = Vec::new();
    for module in jj_lib::submodule::ModulesFile::discover(&bytes) {
        if matches!(
            commit.tree().path_value(&module.path).await?.as_normal(),
            Some(jj_lib::backend::TreeValue::GitSubmodule(_))
        ) && jj_lib::submodule::resolve_url_for_store(directory, commit.store(), &module.url)
            .is_ok()
        {
            modules.push(module);
        }
    }
    Ok(modules)
}

async fn module_declarations(commit: &jj_lib::commit::Commit) -> Result<Vec<u8>, CommandError> {
    use futures::AsyncReadExt as _;
    let path =
        jj_lib::repo_path::RepoPath::from_internal_string(".gitmodules").expect("valid path");
    let value = commit.tree().path_value(path).await?;
    let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
        return Ok(Vec::new());
    };
    let mut bytes = Vec::new();
    commit
        .store()
        .read_file(path, id)
        .await?
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

fn read_checkout(
    registry: &ManagedModules,
    id: Option<Identity>,
) -> Result<CheckoutState, CommandError> {
    CheckoutState::read(registry, id)
        .map_err(|err| user_error_with_message("Failed to read module checkout", err))
}
