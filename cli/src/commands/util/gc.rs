// Copyright 2020 The Jujutsu Authors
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

#[cfg(feature = "git")]
use std::collections::BTreeMap;
#[cfg(feature = "git")]
use std::collections::BTreeSet;
#[cfg(feature = "git")]
use std::io::Write as _;
#[cfg(feature = "git")]
use std::path::PathBuf;
use std::time::SystemTime;

use itertools::Itertools as _;
#[cfg(feature = "git")]
use jj_lib::lfs::RetainedObjects;
use jj_lib::repo::Repo as _;
#[cfg(feature = "git")]
use jj_lib::submodule;

use crate::cli_util::CommandHelper;
#[cfg(feature = "git")]
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::ui::Ui;

pub async fn cmd_util_gc(ui: &mut Ui, command: &CommandHelper) -> Result<(), CommandError> {
    if !command.is_at_head_operation() {
        return Err(user_error(
            "Cannot garbage collect from a non-head operation",
        ));
    }
    let _progress = ui.progress().stage("Collecting unused objects");
    let workspace_command = command.workspace_helper(ui).await?;

    #[cfg(feature = "git")]
    if jj_lib::git::get_git_backend(workspace_command.repo().store()).is_ok() {
        return collect_git(ui, command, &workspace_command).await;
    }
    let repo = workspace_command.repo();
    repo.op_store()
        .gc(std::slice::from_ref(repo.op_id()), SystemTime::now())
        .await?;

    let new_heads = repo.index().all_heads_for_gc()?.collect_vec();
    repo.store()
        .backend()
        .gc(&new_heads, SystemTime::now())
        .await?;
    Ok(())
}

#[cfg(feature = "git")]
async fn collect_git(
    ui: &mut Ui,
    command: &CommandHelper,
    workspace_command: &WorkspaceCommandHelper,
) -> Result<(), CommandError> {
    let root = workspace_command.repo_path().to_owned();
    if workspace_command
        .workspace()
        .repo_loader()
        .owner_metadata()
        .is_some()
    {
        let payloads = submodule::managed_gc::collect(
            workspace_command.repo(),
            &root,
            workspace_command.settings(),
        )
        .await?;
        if payloads > 0 {
            writeln!(ui.status(), "Collected {payloads} LFS objects.")?;
        }
        return Ok(());
    }
    let mut targets = vec![(root.clone(), workspace_command.repo().clone(), None)];
    let mut lifecycle_locks = Vec::new();
    // Acquire every repository lock and validate layouts before collecting anything.
    let paths = submodule::stored_repositories(&root)?;
    let scan = ui
        .progress()
        .stage("Checking repositories for garbage collection");
    for path in &paths {
        let lock = jj_lib::lock::FileLock::try_lock(
            path.parent()
                .expect("shared repository has parent")
                .join("lifecycle.lock"),
        )
        .map_err(|err| user_error(format!("Cannot lock submodule lifecycle: {err}")))?
        .ok_or_else(|| user_error(format!("Submodule repository is busy: {}", path.display())))?;
        lifecycle_locks.push(lock);
        let (settings, _) = command.settings_for_workspace_repository(
            ui,
            workspace_command.workspace_root(),
            path,
        )?;
        let loader = command.load_submodule_repository(&settings, path)?;
        let candidate = submodule::gc::Candidate::load(path)?;
        let repo = loader.load_at_head(None).await?;
        jj_lib::git::get_git_backend(repo.store())?;
        targets.push((path.clone(), repo, Some(candidate)));
    }
    if paths.iter().collect::<BTreeSet<_>>()
        != submodule::stored_repositories(&root)?
            .iter()
            .collect::<BTreeSet<_>>()
    {
        return Err(user_error(
            "Submodule storage changed while acquiring locks; retry GC",
        ));
    }

    drop(scan);
    let mut objects = BTreeMap::<PathBuf, RetainedObjects>::new();
    let mut payloads = 0;
    let progress = ui.progress().start(
        "Collecting unused objects",
        "repositories",
        Some(targets.len() as u64),
    );
    for (path, repo, candidate) in &targets {
        if let Some(candidate) = candidate {
            submodule::gc::synchronize_pins(repo, &objects[candidate.owner()])?;
        }
        let now = SystemTime::now();
        repo.op_store()
            .gc(std::slice::from_ref(repo.op_id()), now)
            .await?;
        if let Ok(backend) = jj_lib::git::get_git_backend(repo.store()) {
            jj_lib::backend::Backend::gc(
                backend,
                &repo.index().all_heads_for_gc()?.collect::<Vec<_>>(),
                now,
            )
            .await?;
            let retained = RetainedObjects::scan(backend)?;
            payloads += retained.collect_payloads(backend)?;
            objects.insert(path.clone(), retained);
        }
        progress.advance(1);
    }
    drop(progress);

    let mut protected = BTreeSet::new();
    let mut repositories = 0;
    for (path, _, _) in &targets {
        repositories += submodule::gc::collect_retired(path)?;
    }
    let mut collected = BTreeSet::new();
    for (path, repo, candidate) in targets.iter().rev() {
        let Some(candidate) = candidate else { continue };
        let discardable = !protected.contains(path) && candidate.can_discard(repo).await?;
        if discardable && !candidate.is_referenced(repo, &objects[candidate.owner()])? {
            candidate.collect()?;
            for (descendant, _, _) in &targets {
                if descendant.starts_with(path) && collected.insert(descendant) {
                    repositories += 1;
                }
            }
        } else if !discardable {
            // Independent local work also protects every containing repository.
            protected.insert(candidate.owner().to_owned());
        }
    }
    if payloads > 0 || repositories > 0 {
        writeln!(
            ui.status(),
            "Collected {payloads} LFS objects and {repositories} submodule repositories."
        )?;
    }
    Ok(())
}
