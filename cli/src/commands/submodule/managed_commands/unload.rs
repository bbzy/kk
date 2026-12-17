// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

pub(in crate::commands::submodule) async fn unload(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let registry = registry(parent)?;
    let owner = parent
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    let wait = parent
        .settings()
        .progress()
        .stage("Waiting for submodule filesystem lock");
    let mut filesystem = ManagedFilesystem::lock(parent.workspace_root(), owner)?;
    drop(wait);
    let selected = select_retained_paths(parent, &registry, paths).await?;
    for (path, state) in &selected.inactive {
        diagnostics::warn_unmanaged(ui, parent.workspace_root(), path, state)?;
    }
    let mut moves = Vec::new();
    let progress = ui.progress().start(
        "Preparing to unload submodules",
        "submodules",
        Some(selected.loaded.len() as u64),
    );
    for (path, id) in &selected.loaded {
        let source = PathBuf::from(path.as_internal_file_string());
        let disk = jj_lib::submodule::child_path(parent.workspace_root(), path)?;
        if !disk.is_dir() {
            return Err(user_error(format!(
                "Module working directory is missing: {}",
                disk.display()
            )));
        }
        ManagedModuleWorkingCopy::check_directory(&disk)?;
        let destination = ManagedModules::unloaded_path(*id);
        moves.push((source, destination));
        progress.advance(1);
    }
    drop(progress);
    if moves.is_empty() {
        return Ok(());
    }
    for ((_, destination), (_, id)) in moves.iter().zip(&selected.loaded) {
        std::fs::create_dir_all(parent.workspace_root().join(destination.parent().unwrap()))?;
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(*id), false)
            .map_err(|err| user_error_with_message("Failed to prepare module unload", err))?;
    }
    filesystem.prepare_moves(&moves)?;
    filesystem.apply()?;
    filesystem.publish()?;
    for (path, _) in selected.loaded {
        writeln!(
            ui.status(),
            "Unloaded submodule {}.",
            parent.format_file_path(&path)
        )?;
    }
    Ok(())
}
