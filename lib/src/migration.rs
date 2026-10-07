// Copyright 2026 The Jujutsu Authors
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

//! In-place migration of Git and colocated Jujutsu repositories.

#[cfg(feature = "git")]
pub mod history;
mod git_cleanup;
mod journal_bytes;
#[cfg(feature = "git")]
pub mod owner;
pub mod owner_history;
mod plain_git;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use prost::Message as _;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::backend::CommitId;
use crate::file_util::normalize_path;
use crate::file_util::path_from_bytes;
use crate::file_util::path_to_bytes;
use crate::file_util::persist_temp_file;
use crate::file_util::relative_path;
use crate::lock::FileLock;
use crate::metadata::{MetadataSession, MetadataStore, ROOT};
use crate::object_id::ObjectId as _;
use crate::op_store::Operation;
use crate::op_store::OperationId;
use crate::op_store::RootOperationData;
use crate::op_store::View;
use jj_local_working_copy::protos::local_working_copy::Checkout;
use crate::protos::simple_workspace_store::Workspaces;
use crate::ref_name::RemoteName;
use crate::ref_name::WorkspaceNameBuf;
use crate::settings::UserSettings;
use crate::simple_op_heads_store::SimpleOpHeadsStore;
use crate::simple_op_store::SimpleOpStore;
use crate::transaction::create_op_metadata;

/// A failed migration. Preflight failures do not alter repository state.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct MigrationError(String);

type Result<T> = std::result::Result<T, MigrationError>;

/// The result of migrating the shared repository.
#[derive(Debug)]
pub struct MigrationSummary {
    /// Whether storage or recorded Git bookkeeping changed.
    pub changed: bool,
    /// All inspected workspace directories, including the repository owner.
    pub workspaces: Vec<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct FileChange {
    path: PathBuf,
    #[serde(default, with = "journal_bytes")]
    before: Option<Vec<u8>>,
    #[serde(default, with = "journal_bytes")]
    after: Option<Vec<u8>>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Journal {
    version: u32,
    repository: PathBuf,
    source: PathBuf,
    destination: PathBuf,
    workspaces: Vec<PathBuf>,
    old_operation: String,
    new_operation: String,
    committed: bool,
    files: Vec<FileChange>,
    metadata_roots: Vec<PathBuf>,
    pointers: Vec<FileChange>,
}

struct MigrationLock(fs::File);

impl Drop for MigrationLock {
    fn drop(&mut self) {
        // A subprocess started by another thread can temporarily inherit the
        // handle until exec. Release the lock explicitly so recovery need not
        // wait for that unrelated process to close its copy.
        self.0.unlock().ok();
    }
}

struct Inspection {
    source: PathBuf,
    destination: PathBuf,
    workspaces: BTreeMap<WorkspaceNameBuf, PathBuf>,
    old_operation: OperationId,
    view: View,
    op_store: Box<dyn crate::op_store::OpStore>,
    owner_metadata: Option<Arc<MetadataSession>>,
    files: Vec<FileChange>,
    metadata_roots: Vec<PathBuf>,
    pointers: Vec<FileChange>,
}

impl Inspection {
    fn changed(&self) -> bool {
        self.source != self.destination
            || !self.files.is_empty()
            || !self.metadata_roots.is_empty()
            || has_git_bookkeeping(&self.view)
    }
}

impl Journal {
    fn metadata_path(&self, path: &Path) -> Result<PathBuf> {
        for root in &self.metadata_roots {
            if let Ok(relative) = path.strip_prefix(root.join(".jj")) {
                return Ok(metadata_dir(root)?.join(relative));
            }
        }
        Ok(path.to_owned())
    }

    fn git_path(&self) -> Result<&Path> {
        if self.source == self.destination {
            return Ok(&self.destination);
        }

        match (self.source.is_dir(), self.destination.is_dir()) {
            (true, false) => Ok(&self.source),
            (false, true) => Ok(&self.destination),
            _ => fail("Migration storage changed unexpectedly; refusing automatic recovery."),
        }
    }

    fn physical_path(&self, path: &Path) -> Result<PathBuf> {
        if let Ok(relative) = path.strip_prefix(&self.destination) {
            Ok(self.git_path()?.join(relative))
        } else {
            Ok(path.to_owned())
        }
    }
}

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(MigrationError(message.into()))
}

fn wrap(error: impl std::fmt::Display) -> MigrationError {
    MigrationError(error.to_string())
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|err| wrap(format!("Cannot read {}: {err}", path.display())))
}

fn optional_read(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(wrap(format!("Cannot read {}: {err}", path.display()))),
    }
}

fn canonical(path: &Path) -> Result<PathBuf> {
    dunce::canonicalize(path)
        .map_err(|err| wrap(format!("Cannot access {}: {err}", path.display())))
}

fn require_type(repo: &Path, directory: &str, expected: &str) -> Result<()> {
    if read(&repo.join(directory).join("type"))? != expected.as_bytes() {
        return fail(format!(
            "Unsupported {directory} metadata; use a compatible Jujutsu version."
        ));
    }

    Ok(())
}

fn metadata_dir(root: &Path) -> Result<PathBuf> {
    let legacy = root.join(".jj");
    let current = root.join(".kk");
    let path = match (legacy.symlink_metadata(), current.symlink_metadata()) {
        (Ok(_), Ok(_)) => return fail(format!("Both .jj and .kk exist in {}.", root.display())),
        (Ok(_), Err(err)) if err.kind() == std::io::ErrorKind::NotFound => legacy,
        (Err(err), Ok(_)) if err.kind() == std::io::ErrorKind::NotFound => current,
        _ => {
            return fail(format!(
                "Cannot locate migration metadata in {}.",
                root.display()
            ));
        }
    };
    if !path.symlink_metadata().map_err(wrap)?.file_type().is_dir() {
        return fail(format!(
            "Migration requires a metadata directory: {}",
            path.display()
        ));
    }
    Ok(path)
}

fn workspace_repo(root: &Path) -> Result<PathBuf> {
    let metadata = metadata_dir(root)?;
    let path = metadata.join("repo");
    if path.is_file() {
        let bytes = read(&path)?;
        let target = path_from_bytes(&bytes).map_err(wrap)?;
        let target = normalize_path(&metadata.join(target));
        if !target.exists()
            && target.ends_with(".jj/repo")
            && let Some(owner) = target.parent().and_then(Path::parent)
        {
            let moved = owner.join(".kk/repo");
            // Only a pending migration may resolve an obsolete pointer.
            if is_incomplete(&moved) {
                return canonical(&moved);
            }
        }
        canonical(&target)
    } else {
        canonical(&path)
    }
}

fn add_workspace(
    workspaces: &mut BTreeMap<WorkspaceNameBuf, PathBuf>,
    root: &Path,
    repo: &Path,
    expected_name: Option<&WorkspaceNameBuf>,
    owner: Option<&Arc<MetadataSession>>,
) -> Result<()> {
    let root = canonical(root)?;
    if workspace_repo(&root)? != repo {
        return fail(format!(
            "Workspace {} belongs to another repository.",
            root.display()
        ));
    }

    let metadata = metadata_dir(&root)?;
    let checkout = if let Some(owner) = owner {
        require_type(
            &metadata,
            "working_copy",
            crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME,
        )?;
        let id = read(&metadata.join("working_copy/owner"))?
            .try_into()
            .map_err(|_| wrap("Invalid owner workspace locator"))?;
        let registry = crate::managed_workspace_store::ManagedWorkspaceStore::new(
            repo.to_owned(),
            owner.scope(ROOT, ROOT),
        );
        let name = registry.workspace_name(id).map_err(wrap)?;
        let scope = owner.scope(ROOT, id);
        let bytes = scope
            .record("checkout", b"")
            .map_err(wrap)?
            .ok_or_else(|| wrap("Missing owner checkout metadata"))?;
        let checkout = Checkout::decode(bytes.as_slice()).map_err(wrap)?;
        if checkout.workspace_name != name.as_str() {
            return fail("Owner checkout and workspace identity disagree.");
        }
        crate::local_working_copy::validate_managed_tree_state(&scope).map_err(wrap)?;
        checkout
    } else {
        require_type(&metadata, "working_copy", "local")?;
        let tree_state_path = metadata.join("working_copy/tree_state");
        crate::local_working_copy::validate_tree_state(&tree_state_path).map_err(|error| {
            wrap(format!(
                "Cannot decode {}: {error}",
                tree_state_path.display()
            ))
        })?;
        Checkout::decode(read(&metadata.join("working_copy/checkout"))?.as_slice()).map_err(wrap)?
    };
    if checkout.operation_id.len() != 64 {
        return fail(format!(
            "Invalid working-copy operation ID in {}",
            root.display()
        ));
    }

    let name: WorkspaceNameBuf = checkout.workspace_name.into();
    if expected_name.is_some_and(|expected| expected != &name) {
        return fail(format!(
            "Workspace identity does not match its recorded path: {}",
            root.display()
        ));
    }

    if let Some(previous) = workspaces.insert(name.clone(), root.clone())
        && previous != root
    {
        return fail(format!(
            "Workspace '{}' has conflicting locations.",
            name.as_symbol()
        ));
    }

    Ok(())
}

fn has_git_bookkeeping(view: &View) -> bool {
    !view.git_heads.is_empty()
        || view.remote_views.contains_key(RemoteName::new("git"))
        || view.git_refs.keys().any(|name| is_local_ref(name.as_str()))
}

fn is_local_ref(name: &str) -> bool {
    name.starts_with("refs/heads/") || name.starts_with("refs/tags/")
}

fn sanitize_view(view: &mut View) {
    for target in view.git_heads.values() {
        view.head_ids.extend(target.iter().flatten().cloned());
    }

    view.git_heads.clear();
    view.git_refs.retain(|name, target| {
        if is_local_ref(name.as_str()) {
            view.head_ids.extend(target.iter().flatten().cloned());
            false
        } else {
            true
        }
    });
    if let Some(remote) = view.remote_views.remove(RemoteName::new("git")) {
        for reference in remote.bookmarks.values().chain(remote.tags.values()) {
            view.head_ids
                .extend(reference.target.iter().flatten().cloned());
        }
    }
}

fn check_git_state(git: &gix::Repository) -> Result<()> {
    check_git_locks(git.git_dir())?;
    if git.state().is_some() {
        return fail("Finish the Git merge/rebase operation before running kk migrate.");
    }

    Ok(())
}

fn check_git_locks(directory: &Path) -> Result<()> {
    for name in [
        "HEAD.lock",
        "index.lock",
        "packed-refs.lock",
        "config.lock",
        "shallow.lock",
        "gc.pid",
    ] {
        if directory.join(name).exists() {
            return fail(format!(
                "Git repository is busy: {}",
                directory.join(name).display()
            ));
        }
    }

    Ok(())
}

fn collect_worktrees(source: &Path) -> Result<BTreeMap<PathBuf, PathBuf>> {
    let directory = source.join("worktrees");
    if !directory.exists() {
        return Ok(BTreeMap::new());
    }

    let mut roots = BTreeMap::new();
    for entry in fs::read_dir(&directory).map_err(wrap)? {
        let entry = entry.map_err(wrap)?;
        if entry.path().join("locked").exists() {
            return fail("Unlock Git worktrees before running kk migrate.");
        }

        let bytes = read(&entry.path().join("gitdir"))?;
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        let gitlink = path_from_bytes(bytes).map_err(wrap)?;
        let gitlink = canonical(&entry.path().join(gitlink))?;
        let root = gitlink
            .parent()
            .ok_or_else(|| wrap("Invalid Git worktree path"))?;
        if gitlink != root.join(".git") {
            return fail(format!(
                "Invalid Git worktree pointer: {}",
                gitlink.display()
            ));
        }
        if !root.join(".jj").is_dir() && !root.join(".kk").is_dir() {
            return fail(format!(
                "Git-only worktree {} is unsupported by kk migrate.",
                root.display()
            ));
        }

        if roots.insert(root.to_owned(), entry.path()).is_some() {
            return fail(format!(
                "Duplicate Git worktree registration: {}",
                root.display()
            ));
        }
    }

    Ok(roots)
}

fn collect_registration_files(
    directory: &Path,
    registration: &Path,
    source: &Path,
    destination: &Path,
    files: &mut Vec<FileChange>,
) -> Result<()> {
    for entry in fs::read_dir(directory).map_err(wrap)? {
        let entry = entry.map_err(wrap)?;
        if entry.file_type().map_err(wrap)?.is_dir() {
            collect_registration_files(&entry.path(), registration, source, destination, files)?;
        } else if entry.file_type().map_err(wrap)?.is_file() {
            let path = entry.path();
            let relative = path.strip_prefix(registration).map_err(wrap)?;
            if relative != Path::new("gitdir")
                && relative != Path::new("commondir")
                && !git_cleanup::is_metadata_path(relative)
            {
                return fail(format!(
                    "Unsupported Git worktree metadata path: {}",
                    path.display()
                ));
            }
            files.push(FileChange {
                path: destination.join(path.strip_prefix(source).map_err(wrap)?),
                before: Some(read(&path)?),
                after: None,
            });
        } else {
            return fail("Unsupported symbolic link in Git worktree bookkeeping.");
        }
    }

    Ok(())
}

fn load_owner_metadata(repo: &Path, writable: bool) -> Result<Option<Arc<MetadataSession>>> {
    if read(&repo.join("store/type"))? != crate::git_backend::GitBackend::MANAGED_NAME.as_bytes() {
        return Ok(None);
    }
    require_type(
        repo,
        "op_store",
        crate::managed_op_store::ManagedOpStore::NAME,
    )?;
    require_type(
        repo,
        "op_heads",
        crate::managed_op_store::ManagedOpHeadsStore::NAME,
    )?;
    require_type(
        repo,
        "workspace_store",
        crate::managed_workspace_store::ManagedWorkspaceStore::NAME,
    )?;
    let metadata = MetadataStore::load(&repo.join("metadata.db"), writable).map_err(wrap)?;
    let owner = metadata.session().map_err(wrap)?;
    if owner.pending_preparation().map_err(wrap)?.is_some() {
        return fail("Interrupted owner metadata operation; resume it before running kk migrate.");
    }
    Ok(Some(Arc::new(owner)))
}

fn operation_heads(
    repo: &Path,
    owner: Option<&Arc<MetadataSession>>,
) -> Box<dyn crate::op_heads_store::OpHeadsStore> {
    if let Some(owner) = owner {
        Box::new(crate::managed_op_store::ManagedOpHeadsStore::new(
            owner.scope(ROOT, ROOT),
        ))
    } else {
        Box::new(SimpleOpHeadsStore::load(&repo.join("op_heads")))
    }
}

async fn inspect(settings: &UserSettings, repo: &Path, selected: &Path) -> Result<Inspection> {
    inspect_with_access(settings, repo, selected, false).await
}

async fn inspect_with_access(
    settings: &UserSettings,
    repo: &Path,
    selected: &Path,
    writable: bool,
) -> Result<Inspection> {
    let owner_metadata = load_owner_metadata(repo, writable)?;
    if owner_metadata.is_none() {
        require_type(repo, "store", "git")?;
        require_type(repo, "op_store", SimpleOpStore::NAME)?;
        require_type(repo, "op_heads", SimpleOpHeadsStore::NAME)?;
    }
    require_type(repo, "index", crate::default_index::DefaultIndexStore::NAME)?;
    if owner_metadata.is_none()
        && let Some(kind) = optional_read(&repo.join("workspace_store/type"))?
        && kind != crate::simple_workspace_store::SimpleWorkspaceStore::NAME.as_bytes()
    {
        return fail("Unsupported workspace-store metadata; use a compatible Jujutsu version.");
    }
    let owner = repo
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| wrap("Cannot determine the repository owner workspace"))?;
    let owner_directory = metadata_dir(owner)?;
    if canonical(&owner_directory.join("repo"))? != repo || owner_directory.join("repo").is_file() {
        return fail("Unsupported repository owner layout.");
    }

    let bytes = read(&repo.join("store/git_target"))?;
    let source = canonical(
        &repo
            .join("store")
            .join(path_from_bytes(&bytes).map_err(wrap)?),
    )?;
    let destination = repo.join("store/git");
    let colocated = source == owner.join(".git");
    if source != destination && !colocated {
        return fail("External Git backing is unsupported by kk migrate.");
    }

    if colocated
        && fs::symlink_metadata(owner.join(".git"))
            .map_err(wrap)?
            .file_type()
            .is_symlink()
    {
        return fail("External Git backing through a symlink is unsupported by kk migrate.");
    }

    if source != destination && fs::symlink_metadata(&destination).is_ok() {
        return fail("The internal Git storage destination already exists.");
    }

    let git = gix::open(&source).map_err(wrap)?;
    check_git_state(&git)?;
    if !colocated && !git.is_bare() {
        return fail("The internal Git repository must be bare.");
    }

    if git
        .config_snapshot()
        .boolean("extensions.worktreeConfig")
        .unwrap_or(false)
    {
        return fail("Per-worktree Git configuration is unsupported by kk migrate.");
    }

    let mut config =
        gix::config::File::from_path_no_includes(source.join("config"), gix::config::Source::Local)
            .map_err(wrap)?;
    if config.raw_value("core.worktree").is_ok() {
        return fail("Explicit core.worktree configuration is unsupported by kk migrate.");
    }

    if colocated {
        if git
            .config_snapshot()
            .sections_by_name("includeIf")
            .is_some()
        {
            return fail("Conditional Git configuration includes are unsupported by kk migrate.");
        }

        // Relative includes outside .git would resolve against a different
        // directory after relocation. Includes inside .git move with it.
        if let Ok(values) = config.raw_values("include.path") {
            let updated: Vec<_> = values
                .iter()
                .map(|value| {
                    let path = path_from_bytes(value).map_err(wrap)?;
                    let resolved = normalize_path(&source.join(path));
                    if value.starts_with(b"~") {
                        Ok(value.to_vec())
                    } else if let Ok(relative) = resolved.strip_prefix(&source) {
                        Ok(path_to_bytes(relative).map_err(wrap)?.to_vec())
                    } else {
                        Ok(path_to_bytes(&resolved).map_err(wrap)?.to_vec())
                    }
                })
                .collect::<Result<_>>()?;
            config
                .raw_values_mut("include.path")
                .map_err(wrap)?
                .set_values(updated)
                .map_err(wrap)?;
        }
    }

    let root_data = RootOperationData {
        root_commit_id: CommitId::from_bytes(git.object_hash().null_ref().as_bytes()),
    };
    let op_store: Box<dyn crate::op_store::OpStore> = if let Some(owner) = &owner_metadata {
        Box::new(crate::managed_op_store::ManagedOpStore::new(
            owner.scope(ROOT, ROOT),
            root_data,
        ))
    } else {
        Box::new(SimpleOpStore::load(&repo.join("op_store"), root_data))
    };
    let heads = operation_heads(repo, owner_metadata.as_ref())
        .get_op_heads()
        .await
        .map_err(wrap)?;
    if heads.len() != 1 {
        return fail("Resolve concurrent Jujutsu operations before running kk migrate.");
    }

    let old_operation = heads[0].clone();
    let operation = op_store
        .read_operation(&old_operation)
        .await
        .map_err(wrap)?;
    let view = op_store.read_view(&operation.view_id).await.map_err(wrap)?;
    let mut workspaces = BTreeMap::new();
    add_workspace(&mut workspaces, owner, repo, None, owner_metadata.as_ref())?;
    add_workspace(
        &mut workspaces,
        selected,
        repo,
        None,
        owner_metadata.as_ref(),
    )?;
    let worktrees = collect_worktrees(&source)?;
    for root in worktrees.keys() {
        add_workspace(&mut workspaces, root, repo, None, owner_metadata.as_ref())?;
    }

    if let Some(owner) = &owner_metadata {
        use crate::workspace_store::WorkspaceStore as _;
        let registry = crate::managed_workspace_store::ManagedWorkspaceStore::new(
            repo.to_owned(),
            owner.scope(ROOT, ROOT),
        );
        for (name, path) in registry.workspace_paths().map_err(wrap)? {
            if view.wc_commit_ids.contains_key(&name) {
                add_workspace(&mut workspaces, &path, repo, Some(&name), Some(owner))?;
            }
        }
    } else if let Some(bytes) = optional_read(&repo.join("workspace_store/index"))? {
        let entries = Workspaces::decode(bytes.as_slice()).map_err(wrap)?;
        for entry in entries.workspaces {
            let name: WorkspaceNameBuf = entry.name.into();
            if view.wc_commit_ids.contains_key(&name) {
                let path = path_from_bytes(&entry.path).map_err(wrap)?;
                add_workspace(
                    &mut workspaces,
                    &repo.join(path),
                    repo,
                    Some(&name),
                    owner_metadata.as_ref(),
                )?;
            }
        }
    }

    for name in view.wc_commit_ids.keys() {
        if !workspaces.contains_key(name) {
            return fail(format!(
                "Cannot locate workspace '{}'; register its path with Jujutsu before migrating.",
                name.as_symbol()
            ));
        }
    }

    check_git_submodules(&workspaces, &source, &worktrees, colocated)?;

    let mut files = Vec::new();
    let mut has_colocated_workspace = false;
    for root in workspaces.values() {
        if crate::workspace::has_virtual_git(root) {
            return fail(format!(
                "Legacy virtual Git view at {} is unsupported; use an older kk version supporting \
                 `kk virtual-git clean` to remove it before migration",
                root.join(".git").display()
            ));
        }
        let dot_git = root.join(".git");
        let metadata = match fs::symlink_metadata(&dot_git) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(wrap(error)),
        };
        if metadata.file_type().is_symlink() {
            return fail(format!(
                "Git symlinks are unsupported: {}",
                dot_git.display()
            ));
        }

        let mut git_path = dot_git.clone();
        if !colocated
            && metadata.is_file()
            && let Some(registration) = worktrees.get(root)
            && matches!(fs::symlink_metadata(owner.join(".git")), Err(error)
                if error.kind() == std::io::ErrorKind::NotFound)
        {
            let target = gix::discover::path::from_gitdir_file(&dot_git).map_err(wrap)?;
            let old_suffix =
                Path::new(".git").join(registration.strip_prefix(&source).map_err(wrap)?);
            let target_owner = target.ancestors().nth(old_suffix.components().count());
            // The common directory may already have moved while the worktree's
            // pointer still names its old location. The registration's backlink
            // was checked above; inspect its HEAD and index at the new location.
            // Resolve the existing workspace prefix, which may be a symlink;
            // the obsolete .git suffix itself can no longer be canonicalized.
            if let Some(target_owner) = target_owner
                && target_owner.join(&old_suffix) == target
                && canonical(target_owner)? == owner
            {
                git_path.clone_from(registration);
            }
        }
        let work_git = gix::open_opts(
            &git_path,
            gix::open::Options::default().open_path_as_is(true),
        )
        .map_err(wrap)?;
        if canonical(work_git.common_dir())? != source {
            // Keep an independent Git repository beside internal kk storage,
            // while still cleaning legacy worktrees backed by this store.
            if source == destination && root.join(".kk").exists() && !worktrees.contains_key(root) {
                continue;
            }
            return fail(format!(
                "Workspace {} has unrelated Git storage.",
                root.display()
            ));
        }

        // Jujutsu defines the migrated workspace state. Cleanup below verifies that
        // Git HEAD, refs, and staged content remain retained by Jujutsu history.
        check_git_state(&work_git)?;
        has_colocated_workspace = true;
        if dot_git.is_file() {
            files.push(FileChange {
                path: dot_git.clone(),
                before: Some(read(&dot_git)?),
                after: None,
            });
        } else if root != owner || !colocated {
            return fail(format!(
                "Unexpected Git directory in workspace {}",
                root.display()
            ));
        }
    }

    let mut metadata_roots = Vec::new();
    let mut pointers = Vec::new();
    let final_repo = owner.join(".kk/repo");
    for root in workspaces.values() {
        let metadata = metadata_dir(root)?;
        if metadata == root.join(".jj") {
            metadata_roots.push(root.clone());
        }
        let path = metadata.join("repo");
        if path.is_file() {
            let before = read(&path)?;
            let after = path_to_bytes(&relative_path(&root.join(".kk"), &final_repo))
                .map_err(wrap)?
                .to_owned();
            if before != after {
                pointers.push(FileChange {
                    path,
                    before: Some(before),
                    after: Some(after),
                });
            }
        }
    }
    // Keep the journal in its original location until secondary metadata has moved.
    metadata_roots.sort_by_key(|root| root == owner);
    if !metadata_roots.is_empty() && !has_colocated_workspace {
        return fail("Only colocated Jujutsu repositories can be migrated to kk.");
    }

    for registration in worktrees.values() {
        collect_registration_files(
            registration,
            registration,
            &source,
            &destination,
            &mut files,
        )?;
    }
    files.extend(
        git_cleanup::collect(
            settings,
            &git,
            &destination,
            op_store.as_ref(),
            &old_operation,
        )
        .await?,
    );
    let before_config = read(&source.join("config"))?;
    if colocated {
        config.set_raw_value("core.bare", "true").map_err(wrap)?;
        files.push(FileChange {
            path: repo.join("store/git_target"),
            before: Some(bytes),
            after: Some(b"git".to_vec()),
        });
    }
    if git.refs.write_reflog != gix::refs::store::WriteReflog::Disable {
        config
            .set_raw_value("core.logAllRefUpdates", "false")
            .map_err(wrap)?;
    }
    let after_config = config.to_string().into_bytes();
    if before_config != after_config {
        files.push(FileChange {
            path: destination.join("config"),
            before: Some(before_config),
            after: Some(after_config),
        });
    }

    files.sort_by(|left, right| left.path.cmp(&right.path));

    Ok(Inspection {
        source,
        destination,
        workspaces,
        old_operation,
        view,
        op_store,
        owner_metadata,
        files,
        metadata_roots,
        pointers,
    })
}

fn check_git_submodules(
    workspaces: &BTreeMap<WorkspaceNameBuf, PathBuf>,
    source: &Path,
    worktrees: &BTreeMap<PathBuf, PathBuf>,
    colocated: bool,
) -> Result<()> {
    // Submodules need their Git storage to deinitialize. Report every affected
    // workspace before suggesting removal of the shared storage.
    let mut initialized = Vec::new();
    for (name, root) in workspaces {
        if !colocated
            && (fs::symlink_metadata(root.join(".git")).is_err()
                || crate::workspace::has_virtual_git(root))
        {
            continue;
        }
        let declarations = crate::submodule::ModulesFile::load(root).map_err(wrap)?;
        for module in declarations.modules().map_err(wrap)? {
            let path = module.path.to_fs_path(root).map_err(wrap)?;
            if fs::symlink_metadata(path.join(".git")).is_ok()
                && !crate::workspace::has_workspace_metadata(&path)
            {
                initialized.push(format!(
                    "  {} (workspace '{}')",
                    path.display(),
                    name.as_symbol()
                ));
            }
        }
    }
    if !initialized.is_empty() {
        return fail(format!(
            "Initialized Git submodules must be deinitialized before running kk \
             migrate:\n{}\nPreserve local changes and run git submodule deinit for these paths in \
             their workspaces before moving or removing Git submodule storage.",
            initialized.join("\n")
        ));
    }

    let mut remaining = Vec::new();
    for directory in std::iter::once(source).chain(worktrees.values().map(PathBuf::as_path)) {
        let storage = directory.join("modules");
        let metadata = match fs::symlink_metadata(&storage) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(wrap(error)),
        };
        if !metadata.is_dir() {
            return fail(format!(
                "Unsupported Git submodule storage path: {}",
                storage.display()
            ));
        }
        if fs::read_dir(&storage)
            .map_err(wrap)?
            .next()
            .transpose()
            .map_err(wrap)?
            .is_some()
        {
            remaining.push(format!("  {}", storage.display()));
        }
    }
    if !remaining.is_empty() {
        return fail(format!(
            "Git submodule storage remains:\n{}\nPreserve any needed data, then move or remove \
             these directories before running kk migrate.",
            remaining.join("\n")
        ));
    }

    Ok(())
}

fn journal_path(repo: &Path) -> PathBuf {
    repo.join("migration/journal.toml")
}

/// Whether ordinary repository loading must wait for migration recovery.
pub fn is_incomplete(repo: &Path) -> bool {
    journal_path(repo).exists() || plain_git::is_incomplete(repo)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| wrap("Invalid migration file path"))?;
    let mut file = NamedTempFile::new_in(parent).map_err(wrap)?;
    if let Ok(metadata) = fs::metadata(path) {
        file.as_file()
            .set_permissions(metadata.permissions())
            .map_err(wrap)?;
    }

    file.write_all(bytes).map_err(wrap)?;
    persist_temp_file(file, path).map_err(wrap)?;
    sync_directory(parent)
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(wrap)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn write_journal(repo: &Path, journal: &Journal) -> Result<()> {
    let path = journal_path(repo);
    fs::create_dir_all(path.parent().expect("journal has a parent")).map_err(wrap)?;
    atomic_write(
        &path,
        toml_edit::ser::to_string(journal).map_err(wrap)?.as_bytes(),
    )
}

fn set_file(path: &Path, bytes: Option<&[u8]>) -> Result<()> {
    if let Some(bytes) = bytes {
        fs::create_dir_all(path.parent().expect("migration file has a parent")).map_err(wrap)?;
        atomic_write(path, bytes)
    } else {
        fs::remove_file(path).map_err(wrap)?;
        sync_directory(path.parent().expect("migration file has a parent"))
    }
}

fn finish_journal(repo: &Path) -> Result<()> {
    remove_empty_directories(&repo.join("store/git/worktrees"))?;
    fs::remove_dir_all(repo.join("migration")).map_err(wrap)?;
    sync_directory(repo)
}

fn remove_empty_directories(directory: &Path) -> Result<()> {
    if !directory.is_dir() {
        return Ok(());
    }

    for entry in fs::read_dir(directory).map_err(wrap)? {
        let entry = entry.map_err(wrap)?;
        if entry.file_type().map_err(wrap)?.is_dir() {
            remove_empty_directories(&entry.path())?;
        }
    }

    if fs::read_dir(directory).map_err(wrap)?.next().is_none() {
        fs::remove_dir(directory).map_err(wrap)?;
    }

    Ok(())
}

fn lock_paths(repo: &Path, workspaces: impl Iterator<Item = PathBuf>) -> Result<Vec<FileLock>> {
    // The exclusive maintenance lock already excludes owner writers. Owner
    // metadata has no per-store lock files or legacy heads directory.
    let mut paths = BTreeSet::new();
    if read(&repo.join("store/type"))? != crate::git_backend::GitBackend::MANAGED_NAME.as_bytes() {
        paths.insert(repo.join("op_heads/heads/lock"));
        if repo.join("workspace_store").is_dir() {
            paths.insert(repo.join("workspace_store/index.lock"));
        }
    }

    for root in workspaces {
        paths.insert(metadata_dir(&root)?.join("working_copy/working_copy.lock"));
    }

    paths
        .into_iter()
        .map(|path| {
            FileLock::try_lock(path.clone())
                .map_err(wrap)?
                .ok_or_else(|| {
                    wrap(format!(
                        "Repository or workspace is busy: {}",
                        path.display()
                    ))
                })
        })
        .collect()
}

async fn recover(repo: &Path) -> Result<()> {
    let Some(bytes) = optional_read(&journal_path(repo))? else {
        return Ok(());
    };
    let text = std::str::from_utf8(&bytes).map_err(wrap)?;
    let journal: Journal = toml_edit::de::from_str(text).map_err(wrap)?;
    let owner = repo
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| wrap("Invalid repository path"))?;
    if !matches!(journal.version, 2..=5)
        || journal.metadata_path(&journal.repository)? != repo
        || journal.destination != journal.repository.join("store/git")
        || (journal.source != journal.destination && journal.source != owner.join(".git"))
        || journal.workspaces.is_empty()
        || journal
            .workspaces
            .iter()
            .any(|path| !path.is_absolute() || normalize_path(path) != *path)
        || journal.files.iter().any(|file| {
            file.path != journal.repository.join("store/git_target")
                && file.path != journal.destination.join("config")
                && !file
                    .path
                    .strip_prefix(&journal.destination)
                    .is_ok_and(git_cleanup::is_metadata_path)
                && !file
                    .path
                    .strip_prefix(journal.destination.join("worktrees"))
                    .is_ok_and(|path| {
                        !path.as_os_str().is_empty()
                            && !path
                                .components()
                                .any(|part| matches!(part, std::path::Component::ParentDir))
                    })
                && !journal
                    .workspaces
                    .iter()
                    .any(|root| file.path == root.join(".git"))
        })
        || journal
            .metadata_roots
            .iter()
            .any(|root| !journal.workspaces.contains(root))
        || journal.pointers.iter().any(|file| {
            !journal.workspaces.iter().any(|root| {
                file.path == root.join(".jj/repo") || file.path == root.join(".kk/repo")
            }) || file.before.is_none()
                || file.after.is_none()
        })
    {
        return fail("Unsupported migration journal; refusing automatic recovery.");
    }

    let _locks = lock_paths(repo, journal.workspaces.iter().cloned())?;
    let owner = load_owner_metadata(repo, true)?;
    if (journal.version == 5) != owner.is_some() {
        return fail("Migration journal and operation storage format disagree.");
    }
    let heads_store = operation_heads(repo, owner.as_ref());
    let heads = heads_store.get_op_heads().await.map_err(wrap)?;
    let old = operation_id(&journal.old_operation)?;
    let new = operation_id(&journal.new_operation)?;
    if journal.committed {
        if heads != [new] {
            return fail("Operation history changed after migration; refusing automatic recovery.");
        }

        if !journal.metadata_path(&journal.destination)?.is_dir()
            || (journal.source != journal.destination && journal.source.exists())
        {
            return fail("Completed migration storage changed; refusing automatic recovery.");
        }

        for change in &journal.files {
            if optional_read(&journal.metadata_path(&change.path)?)? != change.after {
                return fail("Completed migration files changed; refusing automatic recovery.");
            }
        }

        drop(_locks);
        drop(heads_store);
        drop(owner);
        return finish_metadata(&journal, &mut |_| Ok(()));
    }

    if heads.iter().any(|head| head != &old && head != &new) {
        return fail("Operation history changed during migration; refusing automatic recovery.");
    }

    // Validate every file before restoring any of them.
    for change in &journal.files {
        let path = journal.physical_path(&change.path)?;
        let current = optional_read(&path)?;
        if current != change.before && current != change.after {
            return fail(format!(
                "{} changed during migration; refusing automatic recovery.",
                path.display()
            ));
        }
    }

    for change in journal.files.iter().rev() {
        let path = journal.physical_path(&change.path)?;
        if optional_read(&path)? != change.before {
            set_file(&path, change.before.as_deref())?;
        }
    }

    if journal.source != journal.destination && journal.destination.is_dir() {
        fs::rename(&journal.destination, &journal.source).map_err(wrap)?;
        sync_directory(journal.source.parent().expect("source has a parent"))?;
        sync_directory(
            journal
                .destination
                .parent()
                .expect("destination has a parent"),
        )?;
    }

    if let Some(owner) = &owner {
        owner.begin().map_err(wrap)?;
    }
    heads_store
        .update_op_heads(&heads, &old)
        .await
        .map_err(wrap)?;
    if let Some(owner) = &owner {
        owner.commit().map_err(wrap)?;
    }
    finish_journal(repo)
}

/// Migrate a Git or colocated Jujutsu repository without snapshotting files.
///
/// Concurrent Git/Jujutsu writers must be stopped. An interrupted migration is
/// recovered before inspection; incompatible or unreachable workspaces fail
/// preflight without changing the repository.
pub async fn migrate(settings: &UserSettings, selected: &Path) -> Result<MigrationSummary> {
    let preparation = settings
        .progress()
        .stage("Preparing repository for migration");
    let imported = plain_git::prepare(settings, selected).await?;
    drop(preparation);
    let mut result = migrate_with_hook(settings, selected, |_| Ok(())).await?;
    if let Some(imported) = imported {
        imported.finish()?;
        result.changed = true;
    }
    Ok(result)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Prepared,
    Detached,
    Relocated,
    UpdatedFiles,
    Published,
    Committed,
    RenamedMetadata,
    UpdatedPointer,
}

fn finish_metadata(journal: &Journal, hook: &mut impl FnMut(Step) -> Result<()>) -> Result<()> {
    // Validate all directories and pointers before completing any rename.
    for root in &journal.metadata_roots {
        metadata_dir(root)?;
    }
    for pointer in &journal.pointers {
        let path = journal.metadata_path(&pointer.path)?;
        let current = optional_read(&path)?;
        if current != pointer.before && current != pointer.after {
            return fail(format!(
                "{} changed during migration; refusing automatic recovery.",
                path.display()
            ));
        }
    }
    for root in &journal.metadata_roots {
        if metadata_dir(root)? == root.join(".jj") {
            fs::rename(root.join(".jj"), root.join(".kk")).map_err(wrap)?;
            sync_directory(root)?;
            hook(Step::RenamedMetadata)?;
        }
    }
    for pointer in &journal.pointers {
        let path = journal.metadata_path(&pointer.path)?;
        if optional_read(&path)? != pointer.after {
            set_file(&path, pointer.after.as_deref())?;
            hook(Step::UpdatedPointer)?;
        }
    }
    let repo = journal.metadata_path(&journal.repository)?;
    for directory in ["logs", "refs/heads", "refs/tags", "rr-cache"] {
        remove_empty_directories(&repo.join("store/git").join(directory))?;
    }
    finish_journal(&repo)
}

async fn migrate_with_hook(
    settings: &UserSettings,
    selected: &Path,
    mut hook: impl FnMut(Step) -> Result<()>,
) -> Result<MigrationSummary> {
    let selected = canonical(selected)?;
    let selected = selected
        .ancestors()
        .find(|root| {
            root.join(".jj").symlink_metadata().is_ok()
                || root.join(".kk").symlink_metadata().is_ok()
        })
        .ok_or_else(|| wrap("There is no Jujutsu or kk repository at the selected path."))?;
    let repo = workspace_repo(selected)?;
    if repo.join("shallow-journal").exists() {
        return fail("Interrupted shallow maintenance; run `kk shallow` to resume.");
    }
    if repo.join("shallow-fetch-journal").exists() {
        return fail("Interrupted shallow fetch. Retry the original fetch.");
    }
    if repo.join("unshallow-journal").exists() {
        return fail(
            "Interrupted history restoration; rerun the original `kk fetch --unshallow` command.",
        );
    }
    if !is_incomplete(&repo) {
        let inspection = inspect(settings, &repo, selected).await?;
        if !inspection.changed() {
            return Ok(MigrationSummary {
                changed: false,
                workspaces: inspection.workspaces.into_values().collect(),
            });
        }
    }
    // This lock's open handle remains valid when .jj is renamed to .kk.
    // Ordinary kk commands and shallow maintenance use the same lock.
    let migration_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(repo.join("maintenance.lock"))
        .map_err(wrap)?;
    migration_lock
        .try_lock()
        .map_err(|err| wrap(format!("Repository is busy: {err}")))?;
    let _migration_lock = MigrationLock(migration_lock);
    if repo.join("shallow-journal").exists() {
        return fail("Interrupted shallow maintenance; run `kk shallow` to resume.");
    }
    if repo.join("shallow-fetch-journal").exists() {
        return fail("Interrupted shallow fetch. Retry the original fetch.");
    }
    if repo.join("unshallow-journal").exists() {
        return fail(
            "Interrupted history restoration; rerun the original `kk fetch --unshallow` command.",
        );
    }
    recover(&repo).await?;
    let repo = workspace_repo(selected)?;
    let inspection_phase = settings
        .progress()
        .stage("Checking workspaces for migration");
    let inspection = inspect_with_access(settings, &repo, selected, true).await?;
    let _locks = lock_paths(&repo, inspection.workspaces.values().cloned())?;
    let current = inspect(settings, &repo, selected).await?;
    if inspection.old_operation != current.old_operation
        || inspection.workspaces != current.workspaces
        || inspection.files != current.files
        || inspection.metadata_roots != current.metadata_roots
        || inspection.pointers != current.pointers
    {
        return fail(
            "Repository state changed during preflight; retry kk migrate when writers are stopped.",
        );
    }
    drop(current);
    drop(inspection_phase);

    let changed = inspection.changed();
    let roots: Vec<_> = inspection.workspaces.into_values().collect();
    if !changed {
        return Ok(MigrationSummary {
            changed: false,
            workspaces: roots,
        });
    }

    if let Some(owner) = &inspection.owner_metadata {
        owner.begin().map_err(wrap)?;
    }
    let mut view = inspection.view;
    sanitize_view(&mut view);
    let view_id = inspection.op_store.write_view(&view).await.map_err(wrap)?;
    let operation = Operation {
        view_id,
        parents: vec![inspection.old_operation.clone()],
        metadata: create_op_metadata(
            settings,
            "migrate colocated repository to kk".to_owned(),
            false,
        ),
        commit_predecessors: Some(BTreeMap::new()),
    };
    let new_operation = inspection
        .op_store
        .write_operation(&operation)
        .await
        .map_err(wrap)?;
    if let Some(owner) = &inspection.owner_metadata {
        // Make the immutable operation available before the filesystem journal
        // can publish its head. A crash here leaves only an unreachable object.
        owner.commit().map_err(wrap)?;
    } else {
        sync_directory(&repo.join("op_store/views"))?;
        sync_directory(&repo.join("op_store/operations"))?;
    }
    let mut journal = Journal {
        version: if inspection.owner_metadata.is_some() {
            5
        } else {
            4
        },
        repository: repo.clone(),
        source: inspection.source,
        destination: inspection.destination,
        workspaces: roots.clone(),
        old_operation: inspection.old_operation.hex(),
        new_operation: new_operation.hex(),
        committed: false,
        files: inspection.files,
        metadata_roots: inspection.metadata_roots,
        pointers: inspection.pointers,
    };
    let _progress = settings.progress().stage("Migrating repository metadata");
    write_journal(&repo, &journal)?;
    let result = async {
        apply(&repo, &journal, &mut hook).await?;
        journal.committed = true;
        write_journal(&repo, &journal)
    }
    .await;
    if let Err(error) = result {
        drop(_locks);
        // A journal replacement can succeed before its directory sync fails.
        // Recovery may therefore finish a committed metadata rename here too.
        drop(inspection.op_store);
        drop(inspection.owner_metadata);
        return match recover(&repo).await {
            Ok(()) => Err(wrap(format!(
                "Migration failed and was rolled back: {error}"
            ))),
            Err(recovery) => Err(wrap(format!(
                "Migration failed: {error}. Recovery needed: {recovery}. Run kk migrate again."
            ))),
        };
    }

    hook(Step::Committed)?;
    // FileLock removes its path on drop. Release these before moving metadata;
    // the persistent maintenance lock and journal continue to exclude kk writers.
    drop(_locks);
    // Close SQLite handles before a colocated metadata directory is renamed.
    drop(inspection.op_store);
    drop(inspection.owner_metadata);
    finish_metadata(&journal, &mut hook)?;
    Ok(MigrationSummary {
        changed: true,
        workspaces: roots,
    })
}

fn operation_id(hex: &str) -> Result<OperationId> {
    let bytes = crate::hex_util::decode_hex(hex)
        .ok_or_else(|| wrap("Invalid operation ID in migration journal"))?;
    if bytes.len() != 64 {
        return fail("Invalid operation ID length in migration journal.");
    }

    Ok(OperationId::new(bytes))
}

async fn apply(
    repo: &Path,
    journal: &Journal,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<()> {
    hook(Step::Prepared)?;
    // Secondary workspaces must be detached while their old Git pointers work.
    for change in journal.files.iter().filter(|change| change.after.is_none()) {
        set_file(
            &journal.physical_path(&change.path)?,
            change.after.as_deref(),
        )?;
    }

    hook(Step::Detached)?;

    if journal.source != journal.destination {
        fs::rename(&journal.source, &journal.destination).map_err(wrap)?;
        sync_directory(journal.source.parent().expect("source has a parent"))?;
        sync_directory(
            journal
                .destination
                .parent()
                .expect("destination has a parent"),
        )?;
    }

    hook(Step::Relocated)?;

    for change in journal.files.iter().filter(|change| change.after.is_some()) {
        set_file(&change.path, change.after.as_deref())?;
    }

    hook(Step::UpdatedFiles)?;

    // The operation-head lock is already held. Do not use Transaction::publish,
    // which would try to acquire that lock again.
    let owner = load_owner_metadata(repo, true)?;
    if let Some(owner) = &owner {
        owner.begin().map_err(wrap)?;
    }
    operation_heads(repo, owner.as_ref())
        .update_op_heads(
            &[operation_id(&journal.old_operation)?],
            &operation_id(&journal.new_operation)?,
        )
        .await
        .map_err(wrap)?;
    if let Some(owner) = &owner {
        owner.commit().map_err(wrap)?;
    } else {
        sync_directory(&repo.join("op_heads/heads"))?;
    }
    hook(Step::Published)
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;

    use pollster::FutureExt as _;
    use test_case::test_case;

    use super::*;
    use crate::config::StackedConfig;
    use crate::default_backend_factories::default_backend_factories;
    use crate::default_backend_factories::default_working_copy_factories;
    use crate::op_heads_store::OpHeadsStore as _;
    use crate::op_store::OpStore as _;
    use crate::op_store::RefTarget;
    use crate::op_store::RemoteRef;
    use crate::op_store::RemoteRefState;
    use crate::op_store::RemoteView;
    use crate::workspace::Workspace;

    struct Fixture {
        _directory: tempfile::TempDir,
        settings: UserSettings,
        owner: PathBuf,
        child: PathBuf,
        repo: PathBuf,
        root_commit_id: CommitId,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_hash(gix::hash::Kind::Sha1)
        }

        fn with_hash(object_hash: gix::hash::Kind) -> Self {
            Self::with_storage(object_hash, false)
        }

        fn with_storage(object_hash: gix::hash::Kind, managed: bool) -> Self {
            let parent = std::env::var_os("TEMP_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let directory = tempfile::Builder::new()
                .prefix("kk-migration-")
                .tempdir_in(canonical(&parent).unwrap())
                .unwrap();
            let owner = directory.path().join("owner");
            fs::create_dir(&owner).unwrap();
            let settings =
                UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None)
                    .unwrap();
            let (workspace, repo) = if managed {
                Workspace::init_owned_internal_git(
                    &settings,
                    &owner,
                    crate::ref_name::WorkspaceName::DEFAULT,
                    object_hash,
                    &default_backend_factories(),
                )
                .block_on()
                .unwrap()
            } else {
                Workspace::init_internal_git(
                    &settings,
                    &owner,
                    crate::ref_name::WorkspaceName::DEFAULT,
                    object_hash,
                )
                .block_on()
                .unwrap()
            };
            let repo_path = workspace.repo_path().to_owned();
            fs::write(repo_path.join("maintenance.lock"), "").unwrap();
            drop(repo);
            drop(workspace);
            Self {
                child: directory.path().join("child"),
                owner,
                repo: repo_path,
                settings,
                root_commit_id: CommitId::from_bytes(object_hash.null_ref().as_bytes()),
                _directory: directory,
            }
        }

        fn op_store(&self) -> SimpleOpStore {
            SimpleOpStore::load(
                &self.repo.join("op_store"),
                RootOperationData {
                    root_commit_id: self.root_commit_id.clone(),
                },
            )
        }

        fn operation(&self) -> OperationId {
            SimpleOpHeadsStore::load(&self.repo.join("op_heads"))
                .get_op_heads()
                .block_on()
                .unwrap()[0]
                .clone()
        }

        fn view(&self) -> View {
            let store = self.op_store();
            let operation = store.read_operation(&self.operation()).block_on().unwrap();
            store.read_view(&operation.view_id).block_on().unwrap()
        }

        fn update_view(&self, view: &View) {
            let store = self.op_store();
            let old = self.operation();
            let operation = Operation {
                view_id: store.write_view(view).block_on().unwrap(),
                parents: vec![old.clone()],
                metadata: create_op_metadata(&self.settings, "prepare fixture".into(), false),
                commit_predecessors: Some(BTreeMap::new()),
            };
            let new = store.write_operation(&operation).block_on().unwrap();
            SimpleOpHeadsStore::load(&self.repo.join("op_heads"))
                .update_op_heads(&[old], &new)
                .block_on()
                .unwrap();
        }

        fn colocate(&self) {
            let path = self.repo.join("store/git");
            let mut config = gix::config::File::from_path_no_includes(
                path.join("config"),
                gix::config::Source::Local,
            )
            .unwrap();
            config.set_raw_value("core.bare", "false").unwrap();
            fs::write(path.join("config"), config.to_string()).unwrap();
            fs::rename(path, self.owner.join(".git")).unwrap();
            fs::write(self.repo.join("store/git_target"), b"../../../.git").unwrap();
        }

        fn relocate_git(&self) {
            let path = self.owner.join(".git");
            let mut config = gix::config::File::from_path_no_includes(
                path.join("config"),
                gix::config::Source::Local,
            )
            .unwrap();
            config.set_raw_value("core.bare", "true").unwrap();
            fs::write(path.join("config"), config.to_string()).unwrap();
            fs::rename(path, self.repo.join("store/git")).unwrap();
            fs::write(self.repo.join("store/git_target"), b"git").unwrap();
        }

        fn write_commit(&self, message: &str, parents: &[CommitId]) -> CommitId {
            let git = gix::open(self.owner.join(".git")).unwrap();
            let template =
                self.view().wc_commit_ids[crate::ref_name::WorkspaceName::DEFAULT].clone();
            let template = git
                .find_commit(gix::ObjectId::from_hex(template.hex().as_bytes()).unwrap())
                .unwrap();
            let mut commit = template.decode().unwrap().to_owned().unwrap();
            commit.parents = parents
                .iter()
                .map(|id| gix::ObjectId::from_hex(id.hex().as_bytes()).unwrap())
                .collect();
            commit.message = message.into();
            CommitId::from_bytes(git.write_object(&commit).unwrap().as_bytes())
        }

        fn add_child(&self, colocated: bool) {
            fs::create_dir_all(self.child.join(".kk/working_copy")).unwrap();
            fs::write(self.child.join(".kk/repo"), b"../../owner/.kk/repo").unwrap();
            for entry in fs::read_dir(self.owner.join(".kk/working_copy")).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(
                        entry.path(),
                        self.child.join(".kk/working_copy").join(entry.file_name()),
                    )
                    .unwrap();
                }
            }

            let path = self.child.join(".kk/working_copy/checkout");
            let mut checkout = Checkout::decode(fs::read(&path).unwrap().as_slice()).unwrap();
            checkout.workspace_name = "child".into();
            fs::write(path, checkout.encode_to_vec()).unwrap();
            let mut view = self.view();
            let id = view.wc_commit_ids.values().next().unwrap().clone();
            view.wc_commit_ids.insert("child".into(), id);
            self.update_view(&view);
            use crate::workspace_store::WorkspaceStore as _;
            crate::simple_workspace_store::SimpleWorkspaceStore::load(
                &self.repo.join("workspace_store"),
            )
            .unwrap()
            .add(crate::ref_name::WorkspaceName::new("child"), &self.child)
            .unwrap();
            if colocated {
                let git = if self.owner.join(".git").exists() {
                    self.owner.join(".git")
                } else {
                    self.repo.join("store/git")
                };
                let registration = git.join("worktrees/child");
                fs::create_dir_all(&registration).unwrap();
                fs::write(registration.join("HEAD"), "ref: refs/heads/unborn\n").unwrap();
                fs::write(registration.join("commondir"), "../..\n").unwrap();
                fs::write(
                    registration.join("gitdir"),
                    format!("{}\n", self.child.join(".git").display()),
                )
                .unwrap();
                fs::write(
                    self.child.join(".git"),
                    format!("gitdir: {}\n", registration.display()),
                )
                .unwrap();
            }
        }

        fn load(&self, root: &Path) {
            crate::workspace::WorkspaceLoaderFactory::create(
                &crate::workspace::DefaultWorkspaceLoaderFactory,
                root,
            )
            .unwrap()
            .load(
                &self.settings,
                &default_backend_factories(),
                &default_working_copy_factories(),
            )
            .unwrap();
        }

        fn add_obsolete_git_metadata(&self) {
            let git = self.owner.join(".git");
            let mut view = self.view();
            let id = view.wc_commit_ids[crate::ref_name::WorkspaceName::DEFAULT].clone();
            let target = RefTarget::normal(id.clone());
            fs::remove_file(git.join(format!("refs/jj/keep/{}", id.hex()))).unwrap();
            view.git_heads.insert("default".into(), target.clone());
            for name in ["refs/heads/main", "refs/heads/packed", "refs/tags/release"] {
                view.git_refs.insert(name.into(), target.clone());
            }
            view.local_bookmarks.insert("main".into(), target.clone());
            self.update_view(&view);

            for (name, content) in [
                ("HEAD", "ref: refs/heads/main\n".to_owned()),
                ("refs/heads/main", format!("{}\n", id.hex())),
                ("refs/tags/release", format!("{}\n", id.hex())),
                (
                    "packed-refs",
                    format!(
                        "# pack-refs with: sorted\n{} refs/heads/packed\n{} \
                         refs/remotes/origin/main\n",
                        id.hex(),
                        id.hex()
                    ),
                ),
                ("logs/HEAD", "old reflog\n".to_owned()),
                ("logs/refs/heads/main", "old branch reflog\n".to_owned()),
                ("FETCH_HEAD", format!("{}\t\tbranch 'main'\n", id.hex())),
                ("ORIG_HEAD", format!("{}\n", id.hex())),
                ("COMMIT_EDITMSG", "old message\n".to_owned()),
                ("rr-cache/conflict/preimage", "old conflict\n".to_owned()),
            ] {
                let path = git.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            let mut config = fs::read_to_string(git.join("config")).unwrap();
            config.push_str("\n[core]\nlogAllRefUpdates = true\n");
            fs::write(git.join("config"), config).unwrap();
            for directory in [&git, &git.join("worktrees/child")] {
                let output = std::process::Command::new("git")
                    .arg("--git-dir")
                    .arg(directory)
                    .args(["read-tree", "--empty"])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
            }
        }

        fn assert_git_metadata_cleaned(&self) {
            let git = self.repo.join("store/git");
            for name in [
                "index",
                "logs",
                "refs/heads",
                "refs/tags",
                "FETCH_HEAD",
                "ORIG_HEAD",
                "COMMIT_EDITMSG",
                "rr-cache",
                "worktrees",
            ] {
                assert!(!git.join(name).exists(), "{name} remains");
            }
            assert_eq!(
                fs::read(git.join("HEAD")).unwrap(),
                b"ref: refs/heads/kk-unborn\n"
            );
            let git = gix::open(git).unwrap();
            assert!(
                !git.config_snapshot()
                    .boolean("core.logAllRefUpdates")
                    .unwrap()
            );
            assert!(
                git.try_find_reference("refs/heads/packed")
                    .unwrap()
                    .is_none()
            );
            assert!(
                git.try_find_reference("refs/remotes/origin/main")
                    .unwrap()
                    .is_some()
            );
        }

        fn use_legacy_metadata(&mut self) {
            fs::rename(self.owner.join(".kk"), self.owner.join(".jj")).unwrap();
            self.repo = self.owner.join(".jj/repo");
            if self.child.is_dir() {
                fs::rename(self.child.join(".kk"), self.child.join(".jj")).unwrap();
                fs::write(self.child.join(".jj/repo"), b"../../owner/.jj/repo").unwrap();
            }
        }
    }

    fn state(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn visit(root: &Path, path: &Path, output: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    visit(root, &entry.path(), output);
                } else {
                    output.insert(
                        entry.path().strip_prefix(root).unwrap().to_owned(),
                        fs::read(entry.path()).unwrap(),
                    );
                }
            }
        }

        let mut output = BTreeMap::new();
        visit(root, root, &mut output);
        output
    }

    #[test_case(false, false)]
    #[test_case(false, true)]
    #[test_case(true, false)]
    #[test_case(true, true)]
    fn legacy_metadata_and_repository_pointers_are_converted(from_child: bool, absolute: bool) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.use_legacy_metadata();
        if absolute {
            fs::write(
                fixture.child.join(".jj/repo"),
                path_to_bytes(&fixture.repo).unwrap(),
            )
            .unwrap();
        }
        let owner_state = state(&fixture.owner.join(".jj/working_copy"));
        let child_state = state(&fixture.child.join(".jj/working_copy"));
        let revisions = fixture.view().wc_commit_ids;
        let old_operation = fixture.operation();
        let selected = if from_child {
            &fixture.child
        } else {
            &fixture.owner
        };
        let subdirectory = selected.join("nested/directory");
        fs::create_dir_all(&subdirectory).unwrap();
        migrate(&fixture.settings, &subdirectory)
            .block_on()
            .unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        for root in [&fixture.owner, &fixture.child] {
            assert!(!root.join(".jj").exists());
            assert!(!root.join(".git").exists());
            assert!(!root.join(".kk/working_copy/working_copy.lock").exists());
            fixture.load(root);
        }
        assert_eq!(workspace_repo(&fixture.child).unwrap(), fixture.repo);
        assert_eq!(state(&fixture.owner.join(".kk/working_copy")), owner_state);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), child_state);
        assert_eq!(fixture.view().wc_commit_ids, revisions);
        assert_eq!(
            fixture
                .op_store()
                .read_operation(&fixture.operation())
                .block_on()
                .unwrap()
                .parents,
            [old_operation]
        );
        let before = state(fixture._directory.path());
        assert!(
            !migrate(&fixture.settings, &fixture.child)
                .block_on()
                .unwrap()
                .changed
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[cfg(unix)]
    #[test_case("owner", false, false; "owner alias")]
    #[test_case("child", false, false; "child alias")]
    #[test_case("owner", true, false; "owner alias with relocated Git")]
    #[test_case("child", true, false; "child alias with relocated Git")]
    #[test_case("child", false, true; "recover through child alias")]
    #[test_case("child", true, true; "recover relocated Git through child alias")]
    fn workspace_directory_symlinks_are_preserved(
        workspace: &str,
        relocated: bool,
        interrupted: bool,
    ) {
        use crate::workspace_store::WorkspaceStore as _;

        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.use_legacy_metadata();
        let links = fixture._directory.path().join("links");
        fs::create_dir(&links).unwrap();
        let owner_link = links.join("owner");
        let child_link = links.join("child");
        std::os::unix::fs::symlink("../owner", &owner_link).unwrap();
        std::os::unix::fs::symlink("../child", &child_link).unwrap();
        crate::simple_workspace_store::SimpleWorkspaceStore::load(
            &fixture.repo.join("workspace_store"),
        )
        .unwrap()
        .add(crate::ref_name::WorkspaceName::new("child"), &child_link)
        .unwrap();
        fs::write(
            fixture.child.join(".jj/repo"),
            path_to_bytes(&owner_link.join(".jj/repo")).unwrap(),
        )
        .unwrap();
        fs::write(
            fixture.owner.join(".git/worktrees/child/gitdir"),
            format!("{}\n", child_link.join(".git").display()),
        )
        .unwrap();
        fs::write(
            fixture.child.join(".git"),
            format!(
                "gitdir: {}\n",
                owner_link.join(".git/worktrees/child").display()
            ),
        )
        .unwrap();
        if relocated {
            fixture.relocate_git();
        }
        let owner_state = state(&fixture.owner.join(".jj/working_copy"));
        let child_state = state(&fixture.child.join(".jj/working_copy"));
        let revisions = fixture.view().wc_commit_ids;
        let selected = links.join(workspace).join("nested");
        fs::create_dir(&selected).unwrap();
        if interrupted {
            let mut renamed = 0;
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                migrate_with_hook(&fixture.settings, &selected, |step| {
                    if step == Step::RenamedMetadata {
                        renamed += 1;
                        assert_ne!(renamed, 2, "injected interruption");
                    }
                    Ok(())
                })
                .block_on()
            }));
            assert!(result.is_err());
        }
        let summary = migrate(&fixture.settings, &selected).block_on().unwrap();
        assert_eq!(
            summary.workspaces,
            [fixture.child.clone(), fixture.owner.clone()]
        );
        fixture.repo = fixture.owner.join(".kk/repo");
        assert_eq!(fs::read_link(&owner_link).unwrap(), Path::new("../owner"));
        assert_eq!(fs::read_link(&child_link).unwrap(), Path::new("../child"));
        assert_eq!(state(&fixture.owner.join(".kk/working_copy")), owner_state);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), child_state);
        assert_eq!(fixture.view().wc_commit_ids, revisions);
        for root in [&owner_link, &child_link] {
            assert!(!root.join(".jj").exists());
            assert!(!root.join(".git").exists());
            assert_eq!(workspace_repo(root).unwrap(), fixture.repo);
            fixture.load(root);
            assert!(!migrate(&fixture.settings, root).block_on().unwrap().changed);
        }
    }

    #[test_case(Step::Committed, 1, false)]
    #[test_case(Step::RenamedMetadata, 1, false)]
    #[test_case(Step::RenamedMetadata, 2, false)]
    #[test_case(Step::UpdatedPointer, 1, false)]
    #[test_case(Step::Committed, 1, true)]
    #[test_case(Step::RenamedMetadata, 1, true)]
    #[test_case(Step::RenamedMetadata, 2, true)]
    #[test_case(Step::UpdatedPointer, 1, true)]
    fn interrupted_metadata_conversion_resumes(step: Step, occurrence: usize, from_child: bool) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.add_obsolete_git_metadata();
        fixture.use_legacy_metadata();
        let mut visited = 0;
        let interruption = std::panic::catch_unwind(AssertUnwindSafe(|| {
            migrate_with_hook(&fixture.settings, &fixture.child, |current| {
                if current == step {
                    visited += 1;
                    assert_ne!(visited, occurrence, "injected interruption");
                }
                Ok(())
            })
            .block_on()
        }));
        assert!(interruption.is_err());
        let selected = if from_child {
            &fixture.child
        } else {
            &fixture.owner
        };
        migrate(&fixture.settings, selected).block_on().unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        assert!(!is_incomplete(&fixture.repo));
        assert_eq!(workspace_repo(&fixture.child).unwrap(), fixture.repo);
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
        fixture.assert_git_metadata_cleaned();
    }

    #[test_case(false)]
    #[test_case(true)]
    fn conflicting_metadata_is_rejected_before_changes(child_conflict: bool) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.use_legacy_metadata();
        let root = if child_conflict {
            &fixture.child
        } else {
            &fixture.owner
        };
        fs::create_dir(root.join(".kk")).unwrap();
        let before = state(fixture._directory.path());
        assert!(
            migrate(&fixture.settings, &fixture.owner)
                .block_on()
                .is_err()
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn legacy_internal_only_repository_is_out_of_scope() {
        let mut fixture = Fixture::new();
        fixture.use_legacy_metadata();
        let before = state(fixture._directory.path());
        assert!(
            migrate(&fixture.settings, &fixture.owner)
                .block_on()
                .unwrap_err()
                .to_string()
                .contains("Only colocated")
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn metadata_recovery_refuses_changed_pointers() {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.use_legacy_metadata();
        let mut renamed = 0;
        let interruption = std::panic::catch_unwind(AssertUnwindSafe(|| {
            migrate_with_hook(&fixture.settings, &fixture.owner, |step| {
                if step == Step::RenamedMetadata {
                    renamed += 1;
                    assert_ne!(renamed, 2, "injected interruption");
                }
                Ok(())
            })
            .block_on()
        }));
        assert!(interruption.is_err());
        fs::write(fixture.child.join(".kk/repo"), "../../another/repository").unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err();
        assert!(error.to_string().contains("refusing automatic recovery"));
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn migration_respects_running_kk_commands() {
        let fixture = Fixture::new();
        fixture.colocate();
        let lock = fs::File::open(fixture.repo.join("maintenance.lock")).unwrap();
        lock.lock_shared().unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err();
        assert!(error.to_string().contains("busy"));
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn internal_repository_is_unchanged() {
        let fixture = Fixture::new();
        let before = state(fixture._directory.path());
        assert!(
            !migrate(&fixture.settings, &fixture.owner)
                .block_on()
                .unwrap()
                .changed
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn internal_repository_with_colocated_child_is_migrated() {
        let fixture = Fixture::new();
        fixture.add_child(true);
        migrate(&fixture.settings, &fixture.child)
            .block_on()
            .unwrap();
        assert!(!fixture.child.join(".git").exists());
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
    }

    #[test]
    fn sha256_repository_is_migrated() {
        let fixture = Fixture::with_hash(gix::hash::Kind::Sha256);
        fixture.colocate();
        let original = fixture.view().wc_commit_ids;
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
        assert_eq!(fixture.view().wc_commit_ids, original);
        fixture.load(&fixture.owner);
    }

    #[test]
    fn legacy_shared_git_pointers_have_one_owner_head() {
        let fixture = Fixture::new();
        let mut view = fixture.view();
        let (name, id) = view.wc_commit_ids.iter().next().unwrap();
        let name = name.clone();
        let id = id.clone();
        view.git_heads.insert(name, RefTarget::normal(id.clone()));
        fixture.update_view(&view);
        fs::write(
            fixture.repo.join("store/git/HEAD"),
            format!("{}\n", id.hex()),
        )
        .unwrap();
        fixture.colocate();
        fixture.add_child(false);
        fs::write(
            fixture.child.join(".git"),
            format!("gitdir: {}\n", fixture.owner.join(".git").display()),
        )
        .unwrap();
        let original = fixture.view().wc_commit_ids;
        migrate(&fixture.settings, &fixture.child)
            .block_on()
            .unwrap();
        assert_eq!(fixture.view().wc_commit_ids, original);
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
    }

    #[test_case(gix::hash::Kind::Sha1, false)]
    #[test_case(gix::hash::Kind::Sha256, false)]
    #[test_case(gix::hash::Kind::Sha1, true; "shallow root has unborn head")]
    fn unrecorded_git_head_at_first_parent_is_migrated(
        object_hash: gix::hash::Kind,
        shallow: bool,
    ) {
        let mut fixture = Fixture::with_hash(object_hash);
        fixture.colocate();
        fixture.add_child(true);
        let first = fixture.view().wc_commit_ids[crate::ref_name::WorkspaceName::DEFAULT].clone();
        let second = fixture.write_commit("second parent", &[]);
        let merge = fixture.write_commit("working copy", &[first.clone(), second]);
        let mut view = fixture.view();
        view.wc_commit_ids.insert("child".into(), merge.clone());
        view.head_ids.insert(merge.clone());
        assert!(
            !view
                .git_heads
                .contains_key(crate::ref_name::WorkspaceName::new("child"))
        );
        fixture.update_view(&view);
        if shallow {
            fs::write(
                fixture.owner.join(".git/shallow"),
                format!("{}\n", merge.hex()),
            )
            .unwrap();
        } else {
            fs::write(
                fixture.owner.join(".git/worktrees/child/HEAD"),
                format!("{}\n", first.hex()),
            )
            .unwrap();
        }
        fixture.use_legacy_metadata();
        fs::write(fixture.child.join("pending"), b"unsnapshotted bytes\r\n").unwrap();
        let baseline = state(&fixture.child.join(".jj/working_copy"));
        migrate(&fixture.settings, &fixture.child)
            .block_on()
            .unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        assert_eq!(fixture.view().wc_commit_ids, view.wc_commit_ids);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), baseline);
        assert_eq!(
            fs::read(fixture.child.join("pending")).unwrap(),
            b"unsnapshotted bytes\r\n"
        );
        assert!(!fixture.child.join(".git").exists());
        assert!(!has_git_bookkeeping(&fixture.view()));
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
    }

    #[test_case("second-parent")]
    #[test_case("ancestor")]
    #[test_case("working-copy")]
    #[test_case("unborn")]
    #[test_case("recorded-mismatch")]
    #[test_case("recorded-conflict")]
    fn retained_git_head_does_not_need_synchronization(problem: &str) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        let ancestor =
            fixture.view().wc_commit_ids[crate::ref_name::WorkspaceName::DEFAULT].clone();
        let first = fixture.write_commit("first parent", std::slice::from_ref(&ancestor));
        let second = fixture.write_commit("second parent", &[]);
        let merge = fixture.write_commit("working copy", &[first.clone(), second.clone()]);
        let mut view = fixture.view();
        view.wc_commit_ids.insert("child".into(), merge.clone());
        view.head_ids.insert(merge.clone());
        let actual = match problem {
            "second-parent" => Some(&second),
            "ancestor" => Some(&ancestor),
            "working-copy" => Some(&merge),
            "unborn" => None,
            "recorded-mismatch" => {
                view.git_heads
                    .insert("child".into(), RefTarget::normal(second.clone()));
                Some(&first)
            }
            "recorded-conflict" => {
                view.git_heads.insert(
                    "child".into(),
                    RefTarget::from_legacy_form(
                        [ancestor.clone()],
                        [first.clone(), second.clone()],
                    ),
                );
                Some(&first)
            }
            _ => unreachable!(),
        };
        fixture.update_view(&view);
        if let Some(actual) = actual {
            fs::write(
                fixture.owner.join(".git/worktrees/child/HEAD"),
                format!("{}\n", actual.hex()),
            )
            .unwrap();
        }
        fixture.use_legacy_metadata();
        fs::write(fixture.child.join("pending"), b"unsnapshotted bytes\r\n").unwrap();
        let baseline = state(&fixture.child.join(".jj/working_copy"));
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        assert_eq!(fixture.view().wc_commit_ids, view.wc_commit_ids);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), baseline);
        assert_eq!(
            fs::read(fixture.child.join("pending")).unwrap(),
            b"unsnapshotted bytes\r\n"
        );
        assert!(!has_git_bookkeeping(&fixture.view()));
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
    }

    #[test_case("refs/heads/main", true; "stale branch")]
    #[test_case("refs/tags/release", true; "stale tag")]
    #[test_case("refs/heads/main", false; "missing branch")]
    #[test_case("refs/tags/release", false; "missing tag")]
    fn retained_git_refs_do_not_need_synchronization(reference: &str, present: bool) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        let old = fixture.write_commit("old reference target", &[]);
        let mut view = fixture.view();
        view.git_refs
            .insert(reference.into(), RefTarget::normal(old.clone()));
        fixture.update_view(&view);
        let retained_operation = fixture.operation();
        let current = view.wc_commit_ids[crate::ref_name::WorkspaceName::DEFAULT].clone();
        let target = RefTarget::normal(current);
        if present {
            view.git_refs
                .remove(crate::ref_name::GitRefName::new(reference));
        } else {
            view.git_refs.insert(reference.into(), target.clone());
        }
        view.local_bookmarks.insert("main".into(), target.clone());
        view.local_tags.insert("release".into(), target);
        fixture.update_view(&view);
        if present {
            let path = fixture.owner.join(".git").join(reference);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{}\n", old.hex())).unwrap();
        }

        fixture.use_legacy_metadata();
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        let after = fixture.view();
        assert_eq!(after.wc_commit_ids, view.wc_commit_ids);
        assert_eq!(after.local_bookmarks, view.local_bookmarks);
        assert_eq!(after.local_tags, view.local_tags);
        assert!(!has_git_bookkeeping(&after));
        assert!(!fixture.repo.join("store/git").join(reference).exists());
        if present {
            assert!(
                fixture
                    .repo
                    .join(format!("store/git/refs/jj/keep/{}", old.hex()))
                    .exists()
            );
        }
        fixture
            .op_store()
            .read_operation(&retained_operation)
            .block_on()
            .unwrap();
        fixture.load(&fixture.owner);
    }

    #[test]
    fn relative_configuration_includes_keep_their_target() {
        let fixture = Fixture::new();
        let included = fixture.owner.join("included.gitconfig");
        fs::write(
            &included,
            "[remote \"origin\"]\nurl = https://example.invalid/repo\n",
        )
        .unwrap();
        fixture.colocate();
        let config_path = fixture.owner.join(".git/config");
        let mut config = fs::read_to_string(&config_path).unwrap();
        config.push_str("\n[include]\npath = ../included.gitconfig\n");
        fs::write(&config_path, config).unwrap();
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
        let git = gix::open(fixture.repo.join("store/git")).unwrap();
        assert_eq!(
            git.config_snapshot()
                .string("remote.origin.url")
                .unwrap()
                .as_slice(),
            b"https://example.invalid/repo"
        );
    }

    #[test_case(false, false; "owner and ordinary child")]
    #[test_case(false, true; "owner and colocated child")]
    #[test_case(true, false; "ordinary child invocation")]
    #[test_case(true, true; "colocated child invocation")]
    fn shared_workspaces_and_dirty_files_are_preserved(from_child: bool, child_colocated: bool) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(child_colocated);
        fs::write(fixture.owner.join("dirty"), b"owner\r\n").unwrap();
        fs::write(fixture.child.join("dirty"), b"child\r\n").unwrap();
        fs::create_dir_all(fixture.owner.join(".git/lfs/objects")).unwrap();
        fs::write(fixture.owner.join(".git/lfs/objects/payload"), b"lfs bytes").unwrap();
        let original_view = fixture.view();
        let old_operation = fixture.operation();
        let owner_state = state(&fixture.owner.join(".kk/working_copy"));
        let child_state = state(&fixture.child.join(".kk/working_copy"));
        let pointer = fs::read(fixture.child.join(".kk/repo")).unwrap();
        let root = if from_child {
            &fixture.child
        } else {
            &fixture.owner
        };
        let result = migrate(&fixture.settings, root).block_on().unwrap();
        assert!(result.changed);
        assert_eq!(result.workspaces.len(), 2);
        assert!(!fixture.owner.join(".git").exists());
        assert!(!fixture.child.join(".git").exists());
        assert!(!fixture.repo.join("store/git/worktrees").exists());
        assert_eq!(fixture.view().wc_commit_ids, original_view.wc_commit_ids);
        assert_eq!(state(&fixture.owner.join(".kk/working_copy")), owner_state);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), child_state);
        assert_eq!(fs::read(fixture.child.join(".kk/repo")).unwrap(), pointer);
        assert_eq!(fs::read(fixture.owner.join("dirty")).unwrap(), b"owner\r\n");
        assert_eq!(fs::read(fixture.child.join("dirty")).unwrap(), b"child\r\n");
        assert_eq!(
            fs::read(fixture.repo.join("store/git/lfs/objects/payload")).unwrap(),
            b"lfs bytes"
        );
        assert_eq!(
            fixture
                .op_store()
                .read_operation(&fixture.operation())
                .block_on()
                .unwrap()
                .parents,
            [old_operation]
        );
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
        let operation = fixture.operation();
        assert!(!migrate(&fixture.settings, root).block_on().unwrap().changed);
        assert_eq!(fixture.operation(), operation);
    }

    #[test_case(false, false)]
    #[test_case(false, true)]
    #[test_case(true, false)]
    #[test_case(true, true)]
    fn relocated_linked_worktrees_are_migrated(from_child: bool, relative: bool) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.add_obsolete_git_metadata();
        if relative {
            fs::write(
                fixture.child.join(".git"),
                "gitdir: ../owner/.git/worktrees/child\n",
            )
            .unwrap();
        }
        fixture.relocate_git();
        fixture.use_legacy_metadata();
        fs::write(fixture.child.join("pending"), b"unsnapshotted bytes\r\n").unwrap();
        let original = fixture.view().wc_commit_ids;
        let owner_state = state(&fixture.owner.join(".jj/working_copy"));
        let child_state = state(&fixture.child.join(".jj/working_copy"));
        let selected = if from_child {
            &fixture.child
        } else {
            &fixture.owner
        };
        assert!(
            migrate(&fixture.settings, selected)
                .block_on()
                .unwrap()
                .changed
        );
        fixture.repo = fixture.owner.join(".kk/repo");
        assert_eq!(fixture.view().wc_commit_ids, original);
        assert_eq!(state(&fixture.owner.join(".kk/working_copy")), owner_state);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), child_state);
        assert_eq!(
            fs::read(fixture.child.join("pending")).unwrap(),
            b"unsnapshotted bytes\r\n"
        );
        assert!(!fixture.child.join(".git").exists());
        fixture.assert_git_metadata_cleaned();
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
        let before = state(fixture._directory.path());
        assert!(
            !migrate(&fixture.settings, selected)
                .block_on()
                .unwrap()
                .changed
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test_case("pointer")]
    #[test_case("backlink")]
    #[test_case("head")]
    #[test_case("active-head")]
    #[test_case("lock")]
    #[test_case("merge")]
    #[test_case("common-directory")]
    fn inconsistent_relocated_worktrees_fail_without_changes(problem: &str) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        let unretained = fixture.write_commit("Git-only commit", &[]);
        fixture.relocate_git();
        let registration = fixture.repo.join("store/git/worktrees/child");
        match problem {
            "pointer" => {
                fs::write(
                    fixture.child.join(".git"),
                    "gitdir: ../unrelated/.git/worktrees/child\n",
                )
                .unwrap();
            }
            "backlink" => {
                let path = fixture.child.join("other-gitlink");
                fs::write(&path, fs::read(fixture.child.join(".git")).unwrap()).unwrap();
                fs::write(registration.join("gitdir"), path_to_bytes(&path).unwrap()).unwrap();
            }
            "head" => {
                fs::write(registration.join("HEAD"), format!("{}\n", unretained.hex())).unwrap();
            }
            "active-head" => {
                fs::write(registration.join("HEAD"), format!("{}\n", unretained.hex())).unwrap();
                fs::write(
                    fixture.child.join(".git"),
                    format!("gitdir: {}\n", registration.display()),
                )
                .unwrap();
            }
            "lock" => {
                fs::write(registration.join("index.lock"), "busy").unwrap();
            }
            "merge" => {
                fs::write(
                    registration.join("MERGE_HEAD"),
                    format!("{}\n", unretained.hex()),
                )
                .unwrap();
            }
            "common-directory" => {
                let unrelated = fixture._directory.path().join("unrelated.git");
                gix::init_bare(&unrelated).unwrap();
                fs::write(
                    registration.join("commondir"),
                    path_to_bytes(&unrelated).unwrap(),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err();
        if matches!(problem, "head" | "active-head") {
            assert!(
                error.to_string().contains("commit not retained by kk"),
                "{error}"
            );
        }
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test_case(gix::hash::Kind::Sha1, false, false)]
    #[test_case(gix::hash::Kind::Sha1, true, false)]
    #[test_case(gix::hash::Kind::Sha256, false, false)]
    #[test_case(gix::hash::Kind::Sha256, true, false)]
    #[test_case(gix::hash::Kind::Sha1, false, true)]
    #[test_case(gix::hash::Kind::Sha1, true, true)]
    #[test_case(gix::hash::Kind::Sha256, false, true)]
    #[test_case(gix::hash::Kind::Sha256, true, true)]
    fn worktree_head_in_retained_history_is_migrated(
        object_hash: gix::hash::Kind,
        recorded: bool,
        relocated: bool,
    ) {
        let mut fixture = Fixture::with_hash(object_hash);
        fixture.colocate();
        fixture.add_child(true);
        let old_head = fixture.write_commit("old worktree head", &[]);
        let mut view = fixture.view();
        view.head_ids.insert(old_head.clone());
        fixture.update_view(&view);
        let retained_operation = fixture.operation();
        view.head_ids.remove(&old_head);
        if recorded {
            let current = view.wc_commit_ids[crate::ref_name::WorkspaceName::DEFAULT].clone();
            view.git_heads
                .insert("child".into(), RefTarget::normal(current));
        }
        fixture.update_view(&view);
        fs::write(
            fixture.owner.join(".git/worktrees/child/HEAD"),
            format!("{}\n", old_head.hex()),
        )
        .unwrap();
        if relocated {
            fixture.relocate_git();
        }
        fixture.use_legacy_metadata();
        fs::write(fixture.child.join("pending"), b"unsnapshotted bytes\r\n").unwrap();
        let baseline = state(&fixture.child.join(".jj/working_copy"));
        migrate(&fixture.settings, &fixture.child)
            .block_on()
            .unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        assert_eq!(fixture.view().wc_commit_ids, view.wc_commit_ids);
        assert_eq!(state(&fixture.child.join(".kk/working_copy")), baseline);
        assert_eq!(
            fs::read(fixture.child.join("pending")).unwrap(),
            b"unsnapshotted bytes\r\n"
        );
        assert!(!fixture.child.join(".git").exists());
        assert!(!fixture.repo.join("store/git/worktrees").exists());
        assert_eq!(
            fs::read_to_string(
                fixture
                    .repo
                    .join(format!("store/git/refs/jj/keep/{}", old_head.hex()))
            )
            .unwrap(),
            format!("{}\n", old_head.hex())
        );
        let store = fixture.op_store();
        let operation = store
            .read_operation(&retained_operation)
            .block_on()
            .unwrap();
        assert!(
            store
                .read_view(&operation.view_id)
                .block_on()
                .unwrap()
                .head_ids
                .contains(&old_head)
        );
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
        let before = state(fixture._directory.path());
        assert!(
            !migrate(&fixture.settings, &fixture.child)
                .block_on()
                .unwrap()
                .changed
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn legacy_bookkeeping_is_removed_without_losing_refs() {
        let fixture = Fixture::new();
        let mut view = fixture.view();
        let (name, id) = view.wc_commit_ids.iter().next().unwrap();
        let name = name.clone();
        let id = id.clone();
        let target = RefTarget::normal(id.clone());
        view.local_bookmarks
            .insert("feature".into(), target.clone());
        view.local_tags.insert("v1".into(), target.clone());
        view.git_heads.insert(name, target.clone());
        view.git_refs
            .insert("refs/heads/feature".into(), target.clone());
        let remote = RemoteView {
            bookmarks: BTreeMap::from([(
                "feature".into(),
                RemoteRef {
                    target: target.clone(),
                    state: RemoteRefState::Tracked,
                },
            )]),
            ..Default::default()
        };
        view.remote_views.insert("git".into(), remote.clone());
        view.remote_views.insert("origin".into(), remote);
        // Only the synthetic ref keeps this commit visible in the input view.
        view.head_ids.clear();
        fixture.update_view(&view);
        let git_path = fixture.repo.join("store/git");
        let git = gix::open(&git_path).unwrap();
        git.reference(
            "refs/heads/feature",
            gix::ObjectId::from_hex(id.hex().as_bytes()).unwrap(),
            gix::refs::transaction::PreviousValue::Any,
            "fixture",
        )
        .unwrap();
        drop(git);
        fs::write(git_path.join("HEAD"), format!("{}\n", id.hex())).unwrap();
        fixture.colocate();
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
        let after = fixture.view();
        assert!(!has_git_bookkeeping(&after));
        assert_eq!(after.local_bookmarks, view.local_bookmarks);
        assert_eq!(after.local_tags, view.local_tags);
        assert_eq!(
            after.remote_views.get(RemoteName::new("origin")),
            view.remote_views.get(RemoteName::new("origin"))
        );
        assert!(after.head_ids.contains(&id));
        fixture.load(&fixture.owner);
    }

    #[test_case(true; "linked Git worktree")]
    #[test_case(false; "Jujutsu workspace without Git pointer")]
    fn initialized_submodules_are_reported_before_storage(child_colocated: bool) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(child_colocated);
        let storage = fixture.owner.join(".git/modules");
        fs::create_dir_all(storage.join("example")).unwrap();
        let child_storage = fixture.owner.join(".git/worktrees/child/modules");
        if child_colocated {
            fs::create_dir_all(child_storage.join("example/objects")).unwrap();
            fs::write(child_storage.join("example/objects/retained"), b"payload").unwrap();
        }
        for root in [&fixture.owner, &fixture.child] {
            fs::write(
                root.join(".gitmodules"),
                "[submodule \"example\"]\npath = example\nurl = ../example\n[submodule \
                 \"unloaded\"]\npath = unloaded\nurl = ../unloaded\n",
            )
            .unwrap();
            fs::create_dir(root.join("example")).unwrap();
        }
        let owner_module = fixture.owner.join("example");
        let child_module = fixture.child.join("example");
        fs::write(
            owner_module.join(".git"),
            "gitdir: ../.git/modules/example\n",
        )
        .unwrap();
        fs::create_dir(child_module.join(".git")).unwrap();

        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(error.contains("Initialized Git submodules"), "{error}");
        assert!(error.contains(&format!("{} (workspace 'default')", owner_module.display())));
        assert!(error.contains(&format!("{} (workspace 'child')", child_module.display())));
        assert!(error.contains("git submodule deinit"));
        assert!(!error.contains("unloaded"));
        assert!(!error.contains("Git submodule storage remains"));
        assert_eq!(before, state(fixture._directory.path()));

        // Other workspaces must be handled before the shared storage is removed.
        fs::remove_file(owner_module.join(".git")).unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&child_module.display().to_string()),
            "{error}"
        );
        assert!(!error.contains(&owner_module.display().to_string()));
        assert!(!error.contains("Git submodule storage remains"));
        assert_eq!(before, state(fixture._directory.path()));

        fs::remove_dir(child_module.join(".git")).unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(error.contains("Git submodule storage remains"), "{error}");
        assert!(error.contains(&storage.display().to_string()));
        if child_colocated {
            assert!(error.contains(&child_storage.display().to_string()));
        }
        assert!(!error.contains("Initialized Git submodules"));
        assert_eq!(before, state(fixture._directory.path()));

        // An empty storage directory does not block migration.
        fs::remove_dir(storage.join("example")).unwrap();
        if child_colocated {
            fs::remove_dir_all(child_storage.join("example")).unwrap();
        }
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
    }

    #[test_case("modules/example/objects/data", false; "colocated submodule storage")]
    #[test_case("modules/example/objects/data", true; "relocated submodule storage")]
    #[test_case("objects/pack/backup.pack", false; "unknown worktree directory")]
    #[test_case("backup.bin", false; "unknown worktree file")]
    fn worktree_data_is_rejected_before_cleanup(relative: &str, relocated: bool) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        if relocated {
            fixture.relocate_git();
        }
        let source = if relocated {
            fixture.repo.join("store/git")
        } else {
            fixture.owner.join(".git")
        };
        let path = source.join("worktrees/child").join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"repository content that must survive migration").unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err()
            .to_string();
        if relative.starts_with("modules/") {
            assert!(error.contains("Git submodule storage remains"), "{error}");
            assert!(error.contains(&source.join("worktrees/child/modules").display().to_string()));
        } else {
            assert!(
                error.contains("Unsupported Git worktree metadata"),
                "{error}"
            );
            assert!(error.contains(&path.display().to_string()));
        }
        assert_eq!(state(fixture._directory.path()), before);
        assert!(!journal_path(&fixture.repo).exists());
    }

    #[cfg(unix)]
    #[test]
    fn submodule_checks_do_not_read_worktree_storage() {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fs::write(
            fixture.child.join(".gitmodules"),
            "[submodule \"example\"]\npath = example\nurl = ../example\n",
        )
        .unwrap();
        let child_module = fixture.child.join("example");
        fs::create_dir(&child_module).unwrap();
        fs::write(child_module.join(".git"), "gitdir: unused\n").unwrap();
        let storage = fixture.owner.join(".git/worktrees/child/modules");
        fs::create_dir(&storage).unwrap();
        let unreadable = storage.join("unreadable");
        std::os::unix::fs::symlink("missing-object", &unreadable).unwrap();

        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(error.contains("Initialized Git submodules"), "{error}");
        assert!(error.contains(&child_module.display().to_string()));
        fs::remove_file(child_module.join(".git")).unwrap();
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(error.contains("Git submodule storage remains"), "{error}");
        assert!(error.contains(&storage.display().to_string()));
        assert_eq!(
            fs::read_link(unreadable).unwrap(),
            Path::new("missing-object")
        );
        assert!(!journal_path(&fixture.repo).exists());
    }

    #[test_case("missing"; "missing workspace")]
    #[test_case("unregistered"; "unknown workspace path")]
    #[test_case("unrelated"; "wrong repository pointer")]
    #[test_case("git-only"; "git-only worktree")]
    #[test_case("branch"; "unimported Git branch")]
    #[test_case("head"; "unimported Git HEAD")]
    #[test_case("external"; "external backing")]
    #[test_case("metadata"; "incompatible metadata")]
    #[test_case("worktree-config"; "per-worktree configuration")]
    #[test_case("locked"; "locked Git worktree")]
    #[test_case("submodule"; "Git submodule storage")]
    #[test_case("concurrent"; "concurrent operations")]
    #[test_case("core-worktree"; "explicit worktree configuration")]
    #[test_case("include-if"; "conditional includes")]
    #[test_case("git-busy"; "active Git writer")]
    #[test_case("index-metadata"; "incompatible index metadata")]
    #[test_case("workspace-metadata"; "incompatible workspace metadata")]
    #[test_case("tree-metadata"; "corrupt working-copy tree state")]
    fn preflight_errors_do_not_change_files(problem: &str) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        match problem {
            "missing" => fs::remove_dir_all(&fixture.child).unwrap(),
            "unregistered" => {
                fs::remove_file(fixture.repo.join("workspace_store/index")).unwrap();
                fs::remove_dir_all(fixture.owner.join(".git/worktrees")).unwrap();
            }
            "unrelated" => {
                fs::write(fixture.child.join(".kk/repo"), b"../../other/.kk/repo").unwrap();
            }
            "git-only" => fs::remove_dir_all(fixture.child.join(".kk")).unwrap(),
            "branch" => {
                let id = fixture
                    .view()
                    .wc_commit_ids
                    .values()
                    .next()
                    .unwrap()
                    .clone();
                gix::open(fixture.owner.join(".git"))
                    .unwrap()
                    .reference(
                        "refs/heads/unimported",
                        gix::ObjectId::from_hex(id.hex().as_bytes()).unwrap(),
                        gix::refs::transaction::PreviousValue::Any,
                        "fixture",
                    )
                    .unwrap();
            }
            "head" => {
                let id = fixture.write_commit("Git-only commit", &[]);
                fs::write(fixture.owner.join(".git/HEAD"), format!("{}\n", id.hex())).unwrap();
            }
            "external" => {
                fs::rename(
                    fixture.owner.join(".git"),
                    fixture._directory.path().join("external.git"),
                )
                .unwrap();
                fs::write(
                    fixture.repo.join("store/git_target"),
                    fixture
                        ._directory
                        .path()
                        .join("external.git")
                        .to_str()
                        .unwrap(),
                )
                .unwrap();
            }
            "metadata" => fs::write(fixture.repo.join("op_store/type"), "unsupported").unwrap(),
            "worktree-config" => {
                let path = fixture.owner.join(".git/config");
                let mut config = fs::read_to_string(&path).unwrap();
                config.push_str("\n[extensions]\nworktreeConfig = true\n");
                fs::write(path, config).unwrap();
            }
            "locked" => {
                fs::write(fixture.owner.join(".git/worktrees/child/locked"), "locked").unwrap();
            }
            "submodule" => {
                fs::create_dir_all(fixture.owner.join(".git/modules/example")).unwrap();
            }
            "concurrent" => fs::write(
                fixture.repo.join("op_heads/heads").join("00".repeat(64)),
                "",
            )
            .unwrap(),
            "core-worktree" => {
                let path = fixture.owner.join(".git/config");
                let mut config = fs::read_to_string(&path).unwrap();
                config.push_str("\n[core]\nworktree = ..\n");
                fs::write(path, config).unwrap();
            }
            "include-if" => {
                let path = fixture.owner.join(".git/config");
                let mut config = fs::read_to_string(&path).unwrap();
                config.push_str("\n[includeIf \"gitdir:never/\"]\npath = unused\n");
                fs::write(path, config).unwrap();
            }
            "git-busy" => fs::write(fixture.owner.join(".git/index.lock"), "").unwrap(),
            "index-metadata" => fs::write(fixture.repo.join("index/type"), "unsupported").unwrap(),
            "workspace-metadata" => {
                fs::write(fixture.repo.join("workspace_store/type"), "unsupported").unwrap();
            }
            "tree-metadata" => {
                fs::write(fixture.child.join(".kk/working_copy/tree_state"), [0xff]).unwrap();
            }
            _ => unreachable!(),
        }

        let before = state(fixture._directory.path());
        assert!(
            migrate(&fixture.settings, &fixture.owner)
                .block_on()
                .is_err()
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test_case(false, false; "regular index")]
    #[test_case(true, false; "split index")]
    #[test_case(false, true; "relocated regular index")]
    #[test_case(true, true; "relocated split index")]
    fn linked_worktree_staged_content_is_checked_before_cleanup(
        split_index: bool,
        relocated: bool,
    ) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.add_obsolete_git_metadata();
        let git = gix::open(fixture.owner.join(".git")).unwrap();
        let blob = git
            .write_blob(b"only in linked worktree staging area")
            .unwrap();
        let directory = fixture.owner.join(".git/worktrees/child");
        let mut command = std::process::Command::new("git");
        command.arg("--git-dir").arg(&directory).args([
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},staged"),
        ]);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        if split_index {
            let output = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&directory)
                .args(["update-index", "--split-index"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        if relocated {
            fixture.relocate_git();
        }
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("file content not retained by kk"),
            "{error}"
        );
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn owner_preflight_does_not_upgrade_metadata() {
        let fixture = Fixture::with_storage(gix::hash::Kind::Sha1, true);
        let database = fixture.repo.join("metadata.db");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "ALTER TABLE metadata_records DROP COLUMN generation;
             DROP TABLE metadata_record_deletions; PRAGMA user_version=1;",
            )
            .unwrap();
        drop(connection);
        let before = fs::read(&database).unwrap();
        assert!(
            migrate(&fixture.settings, &fixture.owner)
                .block_on()
                .is_err()
        );
        assert_eq!(fs::read(&database).unwrap(), before);
        assert!(!is_incomplete(&fixture.repo));
    }

    #[test]
    fn owner_committed_cleanup_recovers_metadata_rename() {
        let mut fixture = Fixture::with_storage(gix::hash::Kind::Sha1, true);
        fixture.colocate();
        fixture.use_legacy_metadata();
        let locator = fs::read(fixture.owner.join(".jj/working_copy/owner")).unwrap();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            migrate_with_hook(&fixture.settings, &fixture.owner, |step| {
                assert_ne!(step, Step::Committed, "injected interruption");
                Ok(())
            })
            .block_on()
        }));
        assert!(result.is_err());
        assert!(is_incomplete(&fixture.repo));
        migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap();
        fixture.repo = fixture.owner.join(".kk/repo");
        assert!(!fixture.owner.join(".jj").exists());
        assert!(!is_incomplete(&fixture.repo));
        assert_eq!(
            fs::read(fixture.owner.join(".kk/working_copy/owner")).unwrap(),
            locator
        );
        fixture.load(&fixture.owner);
    }

    #[test_case(Step::Prepared, false)]
    #[test_case(Step::UpdatedFiles, false)]
    #[test_case(Step::Published, false)]
    #[test_case(Step::Committed, false)]
    #[test_case(Step::Prepared, true)]
    #[test_case(Step::UpdatedFiles, true)]
    #[test_case(Step::Published, true)]
    #[test_case(Step::Committed, true)]
    fn owner_cleanup_recovers_without_changing_workspace_metadata(step: Step, fresh: bool) {
        for hash in [gix::hash::Kind::Sha1, gix::hash::Kind::Sha256] {
            let fixture = Fixture::with_storage(hash, fresh);
            fs::write(
                fixture.repo.join("store/git/COMMIT_EDITMSG"),
                "old message\n",
            )
            .unwrap();
            if fresh {
                assert!(!fixture.repo.join("op_heads/heads").exists());
            } else {
                owner::migrate(&fixture.settings, &fixture.repo)
                    .block_on()
                    .unwrap();
            }
            let operation = || {
                let owner = load_owner_metadata(&fixture.repo, false).unwrap();
                operation_heads(&fixture.repo, owner.as_ref())
                    .get_op_heads()
                    .block_on()
                    .unwrap()[0]
                    .clone()
            };
            let old = operation();
            let workspace = || {
                let owner = load_owner_metadata(&fixture.repo, false).unwrap().unwrap();
                let id = fs::read(fixture.owner.join(".kk/working_copy/owner"))
                    .unwrap()
                    .try_into()
                    .unwrap();
                let scope = owner.scope(ROOT, id);
                ["checkout", "tree-metadata", "file-states"]
                    .map(|kind| scope.records(kind, b"").unwrap())
            };
            let before = workspace();
            fs::write(fixture.owner.join("pending"), b"unsnapshotted\r\n").unwrap();
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                migrate_with_hook(&fixture.settings, &fixture.owner, |current| {
                    assert_ne!(current, step, "injected interruption");
                    Ok(())
                })
                .block_on()
            }));
            assert!(result.is_err());
            assert!(is_incomplete(&fixture.repo));
            migrate(&fixture.settings, &fixture.owner)
                .block_on()
                .unwrap();
            assert!(!is_incomplete(&fixture.repo));
            assert_ne!(operation(), old);
            assert_eq!(workspace(), before);
            assert_eq!(
                fs::read(fixture.owner.join("pending")).unwrap(),
                b"unsnapshotted\r\n"
            );
            let inspection = inspect(&fixture.settings, &fixture.repo, &fixture.owner)
                .block_on()
                .unwrap();
            assert!(!inspection.changed());
            assert!(inspection.op_store.read_operation(&old).block_on().is_ok());
            assert!(
                !migrate(&fixture.settings, &fixture.owner)
                    .block_on()
                    .unwrap()
                    .changed
            );
        }
    }

    #[test_case(Step::Prepared)]
    #[test_case(Step::Detached)]
    #[test_case(Step::Relocated)]
    #[test_case(Step::UpdatedFiles)]
    #[test_case(Step::Published)]
    fn ordinary_failures_restore_the_original_layout(step: Step) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.add_obsolete_git_metadata();
        let original_operation = fixture.operation();
        let original_git = state(&fixture.owner.join(".git"));
        let original_pointer = fs::read(fixture.child.join(".git")).unwrap();
        let result = migrate_with_hook(&fixture.settings, &fixture.owner, |current| {
            if current == step {
                fail("injected failure")
            } else {
                Ok(())
            }
        })
        .block_on();
        assert!(result.unwrap_err().to_string().contains("rolled back"));
        assert_eq!(fixture.operation(), original_operation);
        assert_eq!(state(&fixture.owner.join(".git")), original_git);
        assert_eq!(
            fs::read(fixture.child.join(".git")).unwrap(),
            original_pointer
        );
        assert!(!is_incomplete(&fixture.repo));
    }

    #[test_case(Step::Prepared)]
    #[test_case(Step::Detached)]
    #[test_case(Step::Relocated)]
    #[test_case(Step::UpdatedFiles)]
    #[test_case(Step::Published)]
    #[test_case(Step::Committed)]
    fn interrupted_migrations_are_recovered_by_rerunning(step: Step) {
        let fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.add_obsolete_git_metadata();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            migrate_with_hook(&fixture.settings, &fixture.child, |current| {
                assert_ne!(current, step, "injected interruption");
                Ok(())
            })
            .block_on()
        }));
        assert!(result.is_err());
        assert!(is_incomplete(&fixture.repo));
        assert!(
            crate::workspace::WorkspaceLoaderFactory::create(
                &crate::workspace::DefaultWorkspaceLoaderFactory,
                &fixture.owner
            )
            .unwrap()
            .load(
                &fixture.settings,
                &default_backend_factories(),
                &default_working_copy_factories()
            )
            .is_err()
        );
        migrate(&fixture.settings, &fixture.child)
            .block_on()
            .unwrap();
        assert!(!is_incomplete(&fixture.repo));
        fixture.load(&fixture.owner);
        fixture.load(&fixture.child);
        fixture.assert_git_metadata_cleaned();
    }

    #[test_case(2)]
    #[test_case(3)]
    fn legacy_journal_byte_arrays_can_still_be_recovered(version: i64) {
        let mut fixture = Fixture::new();
        fixture.colocate();
        fixture.add_child(true);
        fixture.add_obsolete_git_metadata();
        fixture.use_legacy_metadata();
        let original_operation = fixture.operation();
        let original_git = state(&fixture.owner.join(".git"));
        let original_pointer = fs::read(fixture.child.join(".jj/repo")).unwrap();
        let interrupted = std::panic::catch_unwind(AssertUnwindSafe(|| {
            migrate_with_hook(&fixture.settings, &fixture.owner, |step| {
                assert_ne!(step, Step::UpdatedFiles, "injected interruption");
                Ok(())
            })
            .block_on()
        }));
        assert!(interrupted.is_err());

        let path = journal_path(&fixture.repo);
        let mut journal: toml_edit::DocumentMut =
            fs::read_to_string(&path).unwrap().parse().unwrap();
        journal["version"] = toml_edit::value(version);
        for section in ["files", "pointers"] {
            for value in journal[section].as_array_mut().unwrap().iter_mut() {
                let change = value.as_inline_table_mut().unwrap();
                for field in ["before", "after"] {
                    if let Some(encoded) = change.get(field).and_then(|value| value.as_str()) {
                        let bytes = crate::hex_util::decode_hex(encoded).unwrap();
                        let array: toml_edit::Array = bytes.into_iter().map(i64::from).collect();
                        change.insert(field, array.into());
                    }
                }
            }
        }
        fs::write(&path, journal.to_string()).unwrap();
        recover(&fixture.repo).block_on().unwrap();
        assert_eq!(fixture.operation(), original_operation);
        assert_eq!(state(&fixture.owner.join(".git")), original_git);
        assert_eq!(
            fs::read(fixture.child.join(".jj/repo")).unwrap(),
            original_pointer
        );
        assert!(!is_incomplete(&fixture.repo));
    }

    #[test]
    fn recovery_refuses_intervening_modifications() {
        let fixture = Fixture::new();
        fixture.colocate();
        let _interruption = std::panic::catch_unwind(AssertUnwindSafe(|| {
            migrate_with_hook(&fixture.settings, &fixture.owner, |step| {
                assert_ne!(step, Step::UpdatedFiles, "injected interruption");
                Ok(())
            })
            .block_on()
        }));
        fs::write(
            fixture.repo.join("store/git/config"),
            b"intervening configuration",
        )
        .unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err();
        assert!(error.to_string().contains("refusing automatic recovery"));
        assert_eq!(state(fixture._directory.path()), before);
    }

    #[test]
    fn busy_workspace_fails_without_changing_state() {
        let fixture = Fixture::new();
        fixture.colocate();
        let _lock =
            FileLock::lock(fixture.owner.join(".kk/working_copy/working_copy.lock")).unwrap();
        let before = state(fixture._directory.path());
        let error = migrate(&fixture.settings, &fixture.owner)
            .block_on()
            .unwrap_err();
        assert!(error.to_string().contains("busy"));
        assert_eq!(state(fixture._directory.path()), before);
    }
}
