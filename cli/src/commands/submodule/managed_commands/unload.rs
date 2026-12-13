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
    let mut filesystem = ManagedFilesystem::lock(parent.workspace_root(), owner)?;
    let selected = select_retained_paths(parent, &registry, paths).await?;
    let mut moves = Vec::new();
    let mut labels = Vec::new();
    for (path, id) in selected {
        let scope = registry.scope(id);
        let source = PathBuf::from(path.as_internal_file_string());
        let disk = jj_lib::submodule::child_path(parent.workspace_root(), &path)?;
        if !disk.is_dir() {
            return Err(user_error(format!(
                "Module working directory is missing: {}",
                disk.display()
            )));
        }
        ManagedModuleWorkingCopy::check_directory(&disk)?;
        let destination = ManagedModules::unloaded_path(id);
        std::fs::create_dir_all(parent.workspace_root().join(destination.parent().unwrap()))?;
        ManagedModuleWorkingCopy::set_loaded(&scope, false)
            .map_err(|err| user_error_with_message("Failed to prepare module unload", err))?;
        moves.push((source, destination));
        labels.push(path);
    }
    if moves.is_empty() {
        return Ok(());
    }
    filesystem.prepare_moves(&moves)?;
    filesystem.apply()?;
    filesystem.publish()?;
    for path in labels {
        writeln!(
            ui.status(),
            "Unloaded submodule {}.",
            parent.format_file_path(&path)
        )?;
    }
    Ok(())
}
