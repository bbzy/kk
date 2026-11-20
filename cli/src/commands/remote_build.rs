// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use futures::AsyncReadExt as _;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::bundle::sync::SyncPlan;
use jj_lib::commit::Commit;
use jj_lib::git;
use jj_lib::git::GitSettings;
use jj_lib::lfs;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::submodule;
use jj_lib::submodule::ModulesFile;
use jj_lib::submodule::SubmoduleState;
use jj_lib::submodule::SubmoduleStates;
use jj_lib::workspace::Workspace;
use kk_remote_build::RemoteBuildArgs;
use kk_remote_build::Repository;
use kk_remote_build::Source;
use kk_remote_build::SourceBackend;
use kk_remote_build::source::RepositoryTarget;
use sha2::Digest as _;
use sha2::Sha256;
use walkdir::WalkDir;

use super::submodule::sync_checkout;
use crate::cli_util::CommandHelper;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::RemoteBuildExit;
use crate::command_error::user_error;
use crate::ui::Ui;

pub(crate) fn cmd_remote_build(
    ui: &Ui,
    command: &CommandHelper,
    args: &RemoteBuildArgs,
) -> Result<(), CommandError> {
    if command.global_args().no_integrate_operation {
        return Err(user_error(
            "rbuild does not support --no-integrate-operation",
        ));
    }
    let backend = KkSource {
        ui,
        command,
        runtime: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?,
    };
    let code = kk_remote_build::execute(args, command.cwd(), &backend)
        .map_err(|err| user_error(format!("{err:#}")))?;
    if code != 0 {
        return Err(user_error(RemoteBuildExit(u8::try_from(code).unwrap_or(1))));
    }
    Ok(())
}

fn failure(error: impl Into<CommandError>) -> anyhow::Error {
    error.into().into_anyhow()
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn relative(path: &Path) -> Result<()> {
    ensure!(
        path.components().all(|part| match part {
            Component::CurDir => true,
            Component::Normal(name) => ![".kk", ".jj", ".git", ".kk-rbuild"]
                .iter()
                .any(|value| name == *value),
            _ => false,
        }),
        "invalid repository path: {}",
        path.display()
    );
    Ok(())
}

fn contained(root: &Path, path: &Path) -> Result<PathBuf> {
    relative(path)?;
    let mut result = root.to_path_buf();
    for part in path.components() {
        if let Component::Normal(name) = part {
            result.push(name);
            if let Ok(metadata) = fs::symlink_metadata(&result) {
                ensure!(
                    metadata.is_dir(),
                    "repository path is not a directory: {}",
                    result.display()
                );
            }
        }
    }
    Ok(result)
}

fn repository_walk(
    root: &Path,
) -> walkdir::FilterEntry<walkdir::IntoIter, impl FnMut(&walkdir::DirEntry) -> bool> {
    WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            ![".kk", ".jj", ".git", ".kk-rbuild", ".AGENT_PLAYGROUND"]
                .iter()
                .any(|name| entry.file_name() == *name)
        })
}

fn tree_entries(commit: &Commit) -> Result<Vec<(PathBuf, TreeValue)>> {
    let mut result = Vec::new();
    for (path, value) in
        futures::executor::block_on_stream(commit.tree().entries_matching(&EverythingMatcher))
    {
        let value = value?;
        let value = value
            .as_resolved()
            .with_context(|| format!("unresolved conflict at {path:?}"))?;
        if let Some(value) = value {
            result.push((PathBuf::from(path.as_internal_file_string()), value.clone()));
        }
    }
    Ok(result)
}

fn check_runtime_files(root: &Path, state: &Path, entries: &[(PathBuf, TreeValue)]) -> Result<()> {
    for (file, _) in entries {
        let path = root.join(file);
        if let Ok(relative) = path.strip_prefix(state) {
            ensure!(
                relative == Path::new("kk-rbuild.toml") || relative == Path::new(".gitignore"),
                "rbuild state directory contains tracked runtime file: {}",
                path.display()
            );
        }
    }
    Ok(())
}

struct KkSource<'a> {
    ui: &'a Ui,
    command: &'a CommandHelper,
    runtime: tokio::runtime::Runtime,
}

struct RepositoryLocks<'a>(&'a CommandHelper);

impl Drop for RepositoryLocks<'_> {
    fn drop(&mut self) {
        self.0.release_repository_locks();
    }
}

impl KkSource<'_> {
    async fn workspace(&self, root: &Path) -> Result<WorkspaceCommandHelper> {
        self.load_workspace(root)
            .await
            .with_context(|| format!("load repository {}", root.display()))
    }

    async fn load_workspace(&self, root: &Path) -> Result<WorkspaceCommandHelper> {
        let (settings, _) = self
            .command
            .settings_for_new_workspace(self.ui, root)
            .map_err(failure)?;
        let mut workspace = self
            .command
            .load_workspace_at(root, &settings)
            .map_err(failure)?;
        if jj_lib::bundle::snapshot::recover_boundaries(
            workspace.repo_path(),
            workspace.repo_loader(),
        )? {
            workspace = self
                .command
                .load_workspace_at(root, &settings)
                .map_err(failure)?;
            let repo = workspace.repo_loader().load_at_head(None).await?;
            jj_lib::bundle::snapshot::publish(workspace.repo_path(), &repo).await?;
        }
        ensure!(
            workspace.workspace_root() == root,
            "expected repository root: {}",
            root.display()
        );
        let repo = workspace.repo_loader().load_at_head(None).await?;
        self.command
            .for_workable_repo(self.ui, workspace, repo)
            .map_err(failure)
    }

    async fn stored_repo(&self, root: &Path, store: &Path) -> Result<Arc<ReadonlyRepo>> {
        let (settings, _) = self
            .command
            .settings_for_workspace_repository(self.ui, root, store)
            .map_err(failure)?;
        let mut loader = self
            .command
            .load_submodule_repository(&settings, store)
            .map_err(failure)?;
        if jj_lib::bundle::snapshot::recover_boundaries(store, &loader)? {
            loader = self
                .command
                .load_submodule_repository(&settings, store)
                .map_err(failure)?;
            let repo = loader.load_at_head(None).await?;
            jj_lib::bundle::snapshot::publish(store, &repo).await?;
        }
        Ok(loader.load_at_head(None).await?)
    }

    fn repository_name(&self, repo: &ReadonlyRepo, root: &Path) -> Result<String> {
        let git_repo = git::get_git_repo(repo.store())?;
        let mut urls = BTreeMap::new();
        for name in git_repo.remote_names() {
            let name = std::str::from_utf8(&name)?;
            let Some(remote) =
                git::try_find_active_remote(&git_repo, jj_lib::ref_name::RemoteName::new(name))?
            else {
                continue;
            };
            if let Some(url) = remote.url(gix::remote::Direction::Fetch) {
                urls.insert(name.to_owned(), url.to_bstring().to_vec());
            }
        }
        let url = urls
            .get("origin")
            .or_else(|| (urls.len() == 1).then(|| urls.values().next()).flatten());
        if let Some(url) = url {
            let url = std::str::from_utf8(url).context("remote URL is not UTF-8")?;
            return super::clone::clone_destination_for_source(url)
                .map(str::to_owned)
                .context("cannot infer repository name from remote URL");
        }
        ensure!(
            urls.is_empty(),
            "repository {} needs origin or a single fetch remote",
            root.display()
        );
        let store = self
            .repository_store(root)?
            .context("missing source repository storage")?;
        let main_root = store
            .parent()
            .filter(|metadata| metadata.file_name().is_some_and(|name| name == ".kk"))
            .and_then(Path::parent)
            .unwrap_or(root);
        let name = main_root
            .file_name()
            .context("repository has no directory name")?
            .to_str()
            .context("repository name is not UTF-8")?;
        Ok(name.to_owned())
    }

    async fn capture(
        &self,
        root: &Path,
        store: &Path,
        repo: Arc<ReadonlyRepo>,
        mut descriptor: Repository,
        entries: &[(PathBuf, TreeValue)],
        sources: &mut Vec<Source>,
    ) -> Result<()> {
        let modules_path = RepoPathBuf::from_internal_string(".gitmodules")?;
        let modules = if let Some((_, TreeValue::File { id, .. })) = entries
            .iter()
            .find(|(path, _)| path == Path::new(".gitmodules"))
        {
            let mut bytes = Vec::new();
            repo.store()
                .read_file(&modules_path, id)
                .await?
                .read_to_end(&mut bytes)
                .await?;
            ModulesFile::parse(&bytes)?.modules()?
        } else {
            Vec::new()
        };
        if repo.loader().owner_metadata().is_some() {
            let workspace = self.workspace(root).await?;
            descriptor.managed_modules = Some(
                sync_checkout::inputs(&workspace)
                    .await?
                    .into_iter()
                    .map(|input| input.path)
                    .collect(),
            );
            sources.push(Source {
                repository: descriptor,
                store: store.to_path_buf(),
                root: root.to_path_buf(),
            });
            return Ok(());
        }
        sources.push(Source {
            repository: descriptor.clone(),
            store: store.to_path_buf(),
            root: root.to_path_buf(),
        });
        for (path, value) in entries {
            let TreeValue::GitSubmodule(pin) = value else {
                continue;
            };
            let module = modules
                .iter()
                .find(|module| Path::new(module.path.as_internal_file_string()) == path)
                .with_context(|| format!("submodule {} has no declaration", path.display()))?;
            let child_root = submodule::child_path(root, &module.path)?;
            if !child_root.join(".kk").is_dir() {
                continue;
            }

            let child_store = submodule::repository_path(root, &module.path)?;
            ensure!(
                child_store.is_dir(),
                "loaded submodule {} has no local stored repository",
                root.join(path).display()
            );
            let child_workspace = self.workspace(&child_root).await?;
            ensure!(
                fs::canonicalize(child_workspace.repo_path())? == fs::canonicalize(&child_store)?,
                "loaded submodule {} points to a different repository",
                child_root.display()
            );
            let child_repo = child_workspace.repo().clone();
            let child_commit = child_repo
                .store()
                .get_commit_async(pin)
                .await
                .with_context(|| {
                    format!(
                        "missing pinned submodule commit {} at {}",
                        pin.hex(),
                        child_root.display()
                    )
                })?;
            let url = submodule::resolve_url(root, repo.as_ref(), &module.url)?;
            let child = Repository {
                path: descriptor.path.join(path),
                name: descriptor.name.clone(),
                commit: pin.hex(),
                object_format: git::get_git_repo(child_repo.store())?
                    .object_hash()
                    .to_string(),
                parent: Some(descriptor.path.clone()),
                url: Some(url),
                submodule_name: Some(module.name.clone()),
                managed_modules: None,
            };
            let child_entries = tree_entries(&child_commit).with_context(|| {
                format!("capture submodule repository {}", child_root.display())
            })?;
            Box::pin(self.capture(
                &child_root,
                &child_store,
                child_repo,
                child,
                &child_entries,
                sources,
            ))
            .await
            .with_context(|| format!("capture submodule repository {}", child_root.display()))?;
        }
        Ok(())
    }

    async fn sparse(
        &self,
        workspace: &mut WorkspaceCommandHelper,
        patterns: Vec<RepoPathBuf>,
    ) -> Result<()> {
        let (mut locked, _) = workspace
            .start_working_copy_mutation()
            .await
            .map_err(failure)?;
        let stats = locked.locked_wc().set_sparse_patterns(patterns).await?;
        ensure!(stats.skipped_files == 0, "sparse checkout was blocked");
        let operation = locked.locked_wc().old_operation_id().clone();
        locked.finish(operation).await?;
        Ok(())
    }

    fn validate(repositories: &[Repository]) -> Result<()> {
        let mut paths = BTreeSet::new();
        for repo in repositories {
            relative(&repo.path)?;
            ensure!(paths.insert(repo.path.clone()), "duplicate repository path");
            if let Some(modules) = &repo.managed_modules {
                ensure!(
                    repo.parent.is_none(),
                    "managed modules require an owner repository"
                );
                let mut selected = BTreeSet::new();
                for path in modules {
                    relative(path)?;
                    ensure!(
                        !path.as_os_str().is_empty()
                            && path
                                .components()
                                .all(|part| matches!(part, Component::Normal(_))),
                        "invalid managed module path"
                    );
                    ensure!(selected.insert(path), "duplicate managed module path");
                }
            }
            ensure!(
                !repo.name.is_empty()
                    && repo.name != "."
                    && repo.name != ".."
                    && !repo.name.contains(['/', '\\', ':', '\0']),
                "invalid repository name"
            );
            let length = match repo.object_format.as_str() {
                "sha1" => 40,
                "sha256" => 64,
                _ => return Err(anyhow!("unsupported source object hash")),
            };
            ensure!(
                repo.commit.len() == length && repo.commit.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid source commit ID"
            );
            if let Some(parent) = &repo.parent {
                ensure!(
                    parent != &repo.path && paths.contains(parent) && repo.path.starts_with(parent),
                    "submodule parent must precede its child"
                );
                ensure!(repo.url.is_some(), "submodule has no URL");
                ensure!(
                    repo.submodule_name
                        .as_ref()
                        .is_some_and(|name| !name.is_empty()),
                    "submodule has no declaration name"
                );
            }
        }
        Ok(())
    }

    async fn pool(&self, descriptor: &Repository, root: &Path) -> Result<WorkspaceCommandHelper> {
        if self.repository_store(root)?.is_none() {
            fs::create_dir_all(root)?;
            ensure!(
                fs::read_dir(root)?.next().is_none(),
                "repository target is not empty: {}",
                root.display()
            );
            let (settings, _) = self
                .command
                .settings_for_new_workspace(self.ui, root)
                .map_err(failure)?;
            let kind = match descriptor.object_format.as_str() {
                "sha1" => gix::hash::Kind::Sha1,
                "sha256" => gix::hash::Kind::Sha256,
                _ => return Err(anyhow!("unsupported source object hash")),
            };
            Workspace::init_internal_git(
                &settings,
                root,
                jj_lib::ref_name::WorkspaceName::DEFAULT,
                kind,
            )
            .await?;
            let mut workspace = self.workspace(root).await?;
            self.sparse(&mut workspace, Vec::new()).await?;
        }
        let workspace = self.workspace(root).await?;
        ensure!(
            git::get_git_repo(workspace.repo().store())?
                .object_hash()
                .to_string()
                == descriptor.object_format,
            "repository pool object format mismatch"
        );
        Ok(workspace)
    }

    async fn build_workspace(
        &self,
        descriptor: &Repository,
        targets: &[RepositoryTarget],
        work: &Path,
    ) -> Result<WorkspaceCommandHelper> {
        let target = targets
            .iter()
            .find(|target| target.path == descriptor.path)
            .context("missing repository target")?;
        let root = contained(work, &descriptor.path)?;
        if self.repository_store(&root)?.is_none() {
            let owner = self.pool(descriptor, &target.root).await?;
            fs::create_dir_all(&root)?;
            ensure!(
                fs::read_dir(&root)?.next().is_none(),
                "new build workspace is not empty: {}",
                root.display()
            );
            let name = WorkspaceNameBuf::from(format!(
                "build-{}",
                digest(root.as_os_str().as_encoded_bytes())
            ));
            Workspace::init_workspace_with_existing_repo(
                &root,
                owner.repo_path(),
                owner.repo(),
                &*jj_lib::default_backend_factories::default_working_copy_factory(),
                name,
                None,
            )
            .await?;
        }
        let mut workspace = self.workspace(&root).await?;
        ensure!(
            fs::canonicalize(workspace.repo_path())? == fs::canonicalize(&target.store)?,
            "build workspace storage changed during preparation"
        );
        ensure!(
            git::get_git_repo(workspace.repo().store())?
                .object_hash()
                .to_string()
                == descriptor.object_format,
            "build workspace object format mismatch"
        );
        workspace.maybe_snapshot(self.ui).await.map_err(failure)?;
        if workspace.working_copy().sparse_patterns()? != [RepoPathBuf::root()] {
            self.sparse(&mut workspace, vec![RepoPathBuf::root()])
                .await?;
        }
        Ok(workspace)
    }

    async fn unload_unused_submodules(
        &self,
        workspace: &WorkspaceCommandHelper,
        descriptor: &Repository,
        repositories: &[Repository],
    ) -> Result<()> {
        if let Some(selected) = &descriptor.managed_modules {
            return sync_checkout::prune_managed(workspace, selected).await;
        }
        for path in SubmoduleStates::load(workspace.workspace_root())?
            .modules
            .keys()
        {
            if repositories.iter().any(|child| {
                child.parent.as_ref() == Some(&descriptor.path)
                    && child.path == descriptor.path.join(path)
            }) {
                continue;
            }

            let path = submodule::validate_path(path)?;
            let disk = submodule::child_path(workspace.workspace_root(), &path)?;
            if disk.join(".kk").is_dir() {
                workspace
                    .child_workspace_helper_readonly(self.ui, &disk)
                    .await
                    .map_err(failure)?;
                submodule::unload_working_copy(workspace.workspace_root(), &path)?;
            }
        }
        Ok(())
    }
}

impl SourceBackend for KkSource<'_> {
    fn repository_store(&self, root: &Path) -> Result<Option<PathBuf>> {
        let metadata = root.join(".kk");
        if !metadata.try_exists()? {
            return Ok(None);
        }
        ensure!(
            metadata.is_dir(),
            "invalid kk metadata: {}",
            metadata.display()
        );
        let pointer = metadata.join("repo");
        let store = if pointer.is_file() {
            let value = fs::read_to_string(&pointer)?;
            metadata.join(value.trim())
        } else {
            pointer
        };
        ensure!(
            store.is_dir(),
            "invalid kk repository storage: {}",
            store.display()
        );
        Ok(Some(store.canonicalize()?))
    }

    fn snapshot(&self, root: &Path, state: &Path) -> Result<Vec<Source>> {
        self.runtime.block_on(async {
            let mut known: BTreeMap<PathBuf, Vec<(PathBuf, TreeValue)>> = BTreeMap::new();
            let mut formal_roots = Vec::new();
            let mut sources = Vec::new();
            let mut walk = repository_walk(root);
            while let Some(entry) = walk.next() {
                let entry = entry?;
                if !entry.file_type().is_dir() {
                    continue;
                }
                let path = entry.path();
                if formal_roots
                    .iter()
                    .any(|root: &PathBuf| path.starts_with(root))
                {
                    walk.skip_current_dir();
                    continue;
                }
                if !path.join(".kk").is_dir() {
                    continue;
                }
                let owner = known
                    .iter()
                    .filter(|(parent, _)| path.starts_with(parent))
                    .max_by_key(|(parent, _)| parent.components().count());
                if let Some((parent, tracked)) = owner {
                    let relative = path.strip_prefix(parent)?;
                    ensure!(
                        !tracked.iter().any(|(path, _)| path.starts_with(relative)),
                        "nested repository overlaps tracked parent files: {}",
                        path.display()
                    );
                }
                writeln!(
                    self.ui.status(),
                    "Snapshotting source repository {}.",
                    path.display()
                )?;
                async {
                    let _locks = RepositoryLocks(self.command);
                    let mut workspace = self.workspace(path).await?;
                    if let Some(commit) = workspace.get_wc_commit().await.map_err(failure)? {
                        check_runtime_files(path, state, &tree_entries(&commit)?)?;
                    }
                    workspace.maybe_snapshot(self.ui).await.map_err(failure)?;
                    let commit = workspace
                        .get_wc_commit()
                        .await
                        .map_err(failure)?
                        .context("source workspace has no revision")?;
                    let tracked = tree_entries(&commit)?;
                    check_runtime_files(path, state, &tracked)?;
                    // Only capture() decides which formal submodules are loaded.
                    formal_roots.extend(
                        tracked
                            .iter()
                            .filter(|(_, value)| matches!(value, TreeValue::GitSubmodule(_)))
                            .map(|(file, _)| path.join(file)),
                    );
                    let repository = Repository {
                        path: path.strip_prefix(root)?.to_path_buf(),
                        name: self.repository_name(workspace.repo(), path)?,
                        commit: commit.id().hex(),
                        object_format: git::get_git_repo(workspace.repo().store())?
                            .object_hash()
                            .to_string(),
                        parent: None,
                        url: None,
                        submodule_name: None,
                        managed_modules: None,
                    };
                    self.capture(
                        path,
                        workspace.repo_path(),
                        workspace.repo().clone(),
                        repository,
                        &tracked,
                        &mut sources,
                    )
                    .await?;
                    known.insert(path.to_owned(), tracked);
                    Ok::<_, anyhow::Error>(())
                }
                .await
                .with_context(|| format!("snapshot source repository {}", path.display()))?;
            }
            ensure!(
                !sources.is_empty(),
                "no kk repositories in {}",
                root.display()
            );
            Ok(sources)
        })
    }

    fn prepare(
        &self,
        repositories: &[Repository],
        targets: &[RepositoryTarget],
        work: &Path,
    ) -> Result<Vec<PathBuf>> {
        let _locks = RepositoryLocks(self.command);
        Self::validate(repositories)?;
        self.runtime.block_on(async {
            let mut destinations = Vec::new();
            for descriptor in repositories {
                writeln!(
                    self.ui.status(),
                    "Preparing remote repository {}.",
                    work.join(&descriptor.path).display()
                )?;
                async {
                    let workspace = if let Some(parent_path) = &descriptor.parent {
                        let mut parent = self.workspace(&contained(work, parent_path)?).await?;
                        submodule::ensure_storage(parent.workspace_root())?;
                        let module_path = RepoPathBuf::from_relative_path(
                            descriptor.path.strip_prefix(parent_path)?,
                        )?;
                        let root = contained(work, &descriptor.path)?;
                        let url = descriptor.url.as_deref().context("missing child URL")?;
                        let module = jj_lib::submodule::Submodule {
                            name: descriptor
                                .submodule_name
                                .clone()
                                .context("missing child declaration name")?,
                            path: module_path.clone(),
                            url: url.to_owned(),
                        };
                        if root.join(".kk").is_dir()
                            && !submodule::matches_declaration(
                                parent.workspace_root(),
                                &module,
                                url,
                            )?
                        {
                            let _previous =
                                submodule::lock_binding(parent.workspace_root(), &module_path)?;
                            submodule::unload_working_copy(parent.workspace_root(), &module_path)?;
                        }
                        submodule::bind(parent.workspace_root(), &module, url)?;
                        let _lifecycle =
                            submodule::lock_binding(parent.workspace_root(), &module_path)?;
                        if !root.join(".kk").is_dir() {
                            submodule::restore_working_copy(parent.workspace_root(), &module_path)?;
                        }
                        let child = if root.join(".kk").is_dir() {
                            parent
                                .child_workspace_helper_readonly(self.ui, &root)
                                .await
                                .map_err(failure)?
                        } else {
                            super::submodule::create_child(
                                self.ui,
                                &parent,
                                &module_path,
                                &root,
                                descriptor.url.as_deref().context("missing child URL")?,
                            )
                            .await
                            .map_err(failure)?
                            .0
                        };
                        ensure!(
                            git::get_git_repo(child.repo().store())?
                                .object_hash()
                                .to_string()
                                == descriptor.object_format,
                            "submodule object format mismatch"
                        );
                        // Register placement before synchronization, which may fail before checkout.
                        let mut states = SubmoduleStates::load(parent.workspace_root())?;
                        if !states
                            .modules
                            .contains_key(module_path.as_internal_file_string())
                        {
                            states.modules.insert(
                                module_path.as_internal_file_string().to_owned(),
                                SubmoduleState {
                                    url: descriptor.url.clone().context("missing child URL")?,
                                    ..SubmoduleState::default()
                                },
                            );
                            super::submodule::save_states(&mut parent, &states)
                                .await
                                .map_err(failure)?;
                        }
                        destinations.push(root);
                        child
                    } else {
                        let workspace = self.build_workspace(descriptor, targets, work).await?;
                        destinations.push(
                            targets
                                .iter()
                                .find(|target| target.path == descriptor.path)
                                .context("missing repository target")?
                                .root
                                .clone(),
                        );
                        workspace
                    };
                    self.unload_unused_submodules(&workspace, descriptor, repositories)
                        .await?;
                    Ok::<_, anyhow::Error>(())
                }
                .await
                .with_context(|| {
                    format!(
                        "prepare remote repository {}",
                        work.join(&descriptor.path).display()
                    )
                })?;
            }
            Ok(destinations)
        })
    }

    fn sync_to(&self, source: &Source, host: &str, destination: &Path) -> Result<()> {
        let _locks = RepositoryLocks(self.command);
        writeln!(
            self.ui.status(),
            "Synchronizing repository {} to {host}:{}.",
            source.root.display(),
            destination.display()
        )?;
        self.runtime
            .block_on(async {
                let repo = self.stored_repo(&source.root, &source.store).await?;
                let id = CommitId::try_from_hex(&source.repository.commit)
                    .context("invalid source commit")?;
                let commits = vec![repo.store().get_commit_async(&id).await?];
                let mut plan = SyncPlan::prepare(repo.as_ref(), &commits, &source.root).await?;
                plan.retain_available_lfs(repo.as_ref())?;
                let options = GitSettings::from_settings(repo.settings())?.to_subprocess_options();
                super::bundle::sync::send_plan(
                    self.ui,
                    repo.as_ref(),
                    &plan,
                    options,
                    &format!("{host}:{}", destination.display()),
                    None,
                )
                .await
                .map_err(failure)
            })
            .with_context(|| {
                format!(
                    "synchronize repository {} to {host}:{}",
                    source.root.display(),
                    destination.display()
                )
            })
    }

    fn checkout(
        &self,
        repositories: &[Repository],
        targets: &[RepositoryTarget],
        work: &Path,
    ) -> Result<Vec<String>> {
        let _locks = RepositoryLocks(self.command);
        Self::validate(repositories)?;
        self.runtime.block_on(async {
            // Prepare children before their owners. The owner's normal checkout then sees
            // initialized pins, including newly added descendants created during synchronization.
            let mut warnings = Vec::new();
            for descriptor in repositories.iter().rev() {
                let root = contained(work, &descriptor.path)?;
                writeln!(
                    self.ui.status(),
                    "Checking out remote repository {}.",
                    root.display()
                )?;
                async {
                    let mut workspace = if descriptor.parent.is_none() {
                        self.build_workspace(descriptor, targets, work).await?
                    } else {
                        self.workspace(&root).await?
                    };
                    let id = CommitId::try_from_hex(&descriptor.commit)
                        .context("invalid input commit")?;
                    let input = workspace.repo().store().get_commit_async(&id).await?;
                    workspace.maybe_snapshot(self.ui).await.map_err(failure)?;
                    if let Some(selected) = &descriptor.managed_modules {
                        sync_checkout::reconcile_managed(&workspace, &input, selected).await?;
                    }
                    if let Some(parent_path) = &descriptor.parent {
                        workspace
                            .check_out_submodule(&input)
                            .await
                            .map_err(failure)?;
                        submodule::retain_commit(workspace.repo().as_ref(), &id)?;
                        let mut parent = self.workspace(&contained(work, parent_path)?).await?;
                        let mut states = SubmoduleStates::load(parent.workspace_root())?;
                        let path = descriptor
                            .path
                            .strip_prefix(parent_path)?
                            .to_str()
                            .context("submodule path is not UTF-8")?;
                        submodule::finish_binding(
                            parent.workspace_root(),
                            &RepoPathBuf::from_internal_string(path)?,
                            workspace.workspace_name(),
                            &id,
                        )?;
                        states.modules.insert(
                            path.to_owned(),
                            SubmoduleState {
                                url: descriptor.url.clone().context("missing submodule URL")?,
                                checkout: Some(id.hex()),
                                recorded: Some(id.hex()),
                                observed_change: Some(input.change_id().reverse_hex()),
                            },
                        );
                        super::submodule::save_states(&mut parent, &states)
                            .await
                            .map_err(failure)?;
                    } else {
                        let mut tx = workspace.start_transaction();
                        let build = tx
                            .repo_mut()
                            .new_commit(vec![id], input.tree())
                            .write()
                            .await?;
                        tx.edit(&build)?;
                        let stats = tx
                            .finish_with_checkout_stats(self.ui, "prepare remote build workspace")
                            .await
                            .map_err(failure)?;
                        ensure!(
                            stats.skipped_files == 0,
                            "build checkout blocked by existing files"
                        );
                    }
                    if let Some(selected) = &descriptor.managed_modules {
                        sync_checkout::checkout_managed(
                            self.ui,
                            &workspace,
                            selected,
                            &mut warnings,
                        )
                        .await?;
                    }
                    let cache =
                        lfs::Cache::from_backend(git::get_git_backend(workspace.repo().store())?)?;
                    let mut unavailable = Vec::new();
                    for entry in lfs::list_files(
                        workspace.repo().store(),
                        workspace.workspace_root(),
                        &input.tree(),
                    )
                    .await?
                    {
                        if cache.open(&entry.pointer)?.is_none() {
                            unavailable.push(entry.path.as_internal_file_string().to_owned());
                        }
                    }
                    if !unavailable.is_empty() {
                        warnings.push(format!(
                            "{} LFS files in {} remain pointers because their contents are \
                             unavailable: {}. Continuing the build.",
                            unavailable.len(),
                            root.display(),
                            unavailable.join(", ")
                        ));
                    }
                    Ok::<_, anyhow::Error>(())
                }
                .await
                .with_context(|| format!("check out remote repository {}", root.display()))?;
            }
            Ok(warnings)
        })
    }

    fn protected_files(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let _locks = RepositoryLocks(self.command);
        self.runtime.block_on(async {
            let mut files = Vec::new();
            for entry in repository_walk(root) {
                let entry = entry?;
                if entry.file_type().is_dir() && entry.path().join(".kk").is_dir() {
                    async {
                        let workspace = self.workspace(entry.path()).await?;
                        let commit = workspace
                            .get_wc_commit()
                            .await
                            .map_err(failure)?
                            .context("build workspace has no revision")?;
                        files.extend(
                            tree_entries(&commit)?
                                .into_iter()
                                .filter(|(_, value)| !matches!(value, TreeValue::GitSubmodule(_)))
                                .map(|(path, _)| entry.path().join(path)),
                        );
                        if workspace
                            .workspace()
                            .repo_loader()
                            .owner_metadata()
                            .is_some()
                        {
                            for input in sync_checkout::inputs(&workspace).await? {
                                files.extend(
                                    tree_entries(&input.commit)?
                                        .into_iter()
                                        .filter(|(_, value)| {
                                            !matches!(value, TreeValue::GitSubmodule(_))
                                        })
                                        .map(|(path, _)| {
                                            workspace.workspace_root().join(&input.path).join(path)
                                        }),
                                );
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    }
                    .await
                    .with_context(|| {
                        format!(
                            "list protected files in repository {}",
                            entry.path().display()
                        )
                    })?;
                }
            }
            Ok(files)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::command_error::user_error_with_message;

    #[test]
    fn source_failure_preserves_causes_and_hints() {
        let mut error = user_error_with_message(
            "load revision",
            io::Error::new(io::ErrorKind::NotFound, "missing object"),
        )
        .hinted("restore the object");
        error.add_formatted_hint_with(|formatter| writeln!(formatter, "check the repository"));
        assert_eq!(
            failure(error).to_string(),
            "load revision\nCaused by: missing object\nHint: restore the object\nHint: check the \
             repository"
        );
    }
}
