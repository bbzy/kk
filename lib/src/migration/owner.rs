// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Recoverable conversion of legacy KK metadata into one owner database.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jj_local_util::file_util::{FileIdentity, path_from_bytes};
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::{Identity, MetadataSession, MetadataStore, ROOT};
use prost::Message as _;
use serde::{Deserialize, Serialize};

use crate::git_backend::GitBackend;
use crate::local_working_copy::LocalWorkingCopy;
use crate::managed_op_store::{ManagedOpHeadsStore, ManagedOpStore};
use crate::managed_workspace_store::ManagedWorkspaceStore;
use crate::op_store::{OpStore as _, OperationId, RootOperationData};
use jj_local_working_copy::protos::local_working_copy;
use crate::protos::simple_workspace_store;
use crate::ref_name::WorkspaceNameBuf;
use crate::settings::UserSettings;
use crate::simple_op_store::SimpleOpStore;
use crate::store::Store;
use crate::submodule::SubmoduleStates;
use crate::submodule::managed::ManagedModules;
use crate::submodule::managed_working_copy::ManagedModuleWorkingCopy;
use crate::workspace_store::WorkspaceStore as _;

const JOURNAL: &str = "owner-migration.json";
const GATE: &[u8] = b"owner_migration_in_progress_v1";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Repository {
    path: PathBuf,
    parent: Option<usize>,
    name: String,
    url: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    repository: usize,
    root: PathBuf,
    name: String,
    namespace: Identity,
    owner: Identity,
    owner_root: PathBuf,
    parent: Option<usize>,
    placement: Option<String>,
    cached: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    from: PathBuf,
    to: PathBuf,
    identity: Identity,
    #[serde(default)]
    copy: Option<DirectoryCopy>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectoryCopy {
    temporary: PathBuf,
    identity: Identity,
    ready: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    id: Identity,
    root: PathBuf,
    repositories: Vec<Repository>,
    workspaces: Vec<Workspace>,
    moves: Vec<Move>,
}

#[derive(Deserialize)]
struct Binding {
    key: String,
    workspace: String,
    initialized: bool,
}

#[derive(Serialize, Deserialize)]
struct RepositoryIdentity {
    name: String,
    url: String,
}

/// Identifies interrupted conversion before loading any storage-type markers.
pub fn pending(repository: &Path) -> bool {
    repository.join(JOURNAL).exists()
}

/// Supported pre-owner backend markers, including locally projected history.
pub fn is_legacy_backend(marker: &str) -> bool {
    matches!(
        marker.trim(),
        GitBackend::NAME | crate::shallow::HistoryGraph::STORE_TYPE
    )
}

/// Existing maintenance must finish in its original format before conversion.
pub fn maintenance_pending(repository: &Path) -> super::Result<bool> {
    Ok(!pending_repositories(repository)?.is_empty())
}

/// Enumerates legacy maintenance journals, including stores without a binding in this workspace.
pub fn pending_repositories(repository: &Path) -> super::Result<Vec<PathBuf>> {
    let mut pending = Vec::new();
    let mut repositories = vec![repository.to_owned()];
    while let Some(path) = repositories.pop() {
        if [
            "shallow-journal",
            "unshallow-journal",
            "shallow-fetch-journal",
            "bundle-import-journal",
        ]
        .iter()
        .any(|name| path.join(name).exists())
        {
            pending.push(path.clone());
        }
        let children = path.join("submodules/repositories");
        if !children.exists() {
            continue;
        }
        for entry in
            fs::read_dir(children).map_err(|error| super::MigrationError(error.to_string()))?
        {
            let entry = entry.map_err(|error| super::MigrationError(error.to_string()))?;
            let child = entry.path().join("repo");
            if child.is_dir() {
                crate::submodule::gc::Candidate::load(&child)
                    .map_err(|error| super::MigrationError(error.to_string()))?;
                repositories.push(child);
            }
        }
    }
    Ok(pending)
}

/// Resolves legacy shared child stores to their single metadata owner.
pub fn root_repository(repository: &Path) -> super::Result<PathBuf> {
    let mut root = repository.to_owned();
    while root
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .is_some_and(|name| name == "repositories")
        && root
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|name| name == "submodules")
    {
        let candidate = crate::submodule::gc::Candidate::load(&root)
            .map_err(|error| super::MigrationError(error.to_string()))?;
        root = candidate.owner().to_owned();
    }
    Ok(root)
}

/// Converts under the caller's exclusive repository maintenance lock.
/// Read-only callers must not enter this function. The source repository and
/// build checkout are not converted unless a caller explicitly uses this API.
pub async fn migrate(settings: &UserSettings, repository: &Path) -> super::Result<bool> {
    migrate_impl(settings, repository)
        .await
        .map_err(|error| super::MigrationError(format!("Owner metadata migration: {error}")))
}

async fn migrate_impl(settings: &UserSettings, repository: &Path) -> Result<bool> {
    let repository = fs::canonicalize(repository)?;
    if root_repository(&repository)? != repository {
        return Err("A shared submodule must be migrated by its root owner".into());
    }
    let _migration = FileLock::lock(repository.join("owner-migration.lock"))?;
    let path = repository.join(JOURNAL);
    if !path.exists()
        && fs::read_to_string(repository.join("store/type"))?.trim() == GitBackend::MANAGED_NAME
    {
        return Ok(false);
    }
    let mut journal = if path.exists() {
        let journal: Journal = serde_json::from_slice(&fs::read(&path)?)?;
        if journal.version != 1 || journal.root != repository || journal.id == ROOT {
            return Err("Invalid owner migration journal".into());
        }
        journal
    } else {
        if repository.join("metadata.db").exists() {
            return Err("Unexplained owner database exists before migration".into());
        }
        inspect(&repository)?
    };
    validate_journal(&journal)?;
    let mut locks = Vec::new();
    let mut maintenance = Vec::new();
    for repo in journal.repositories.iter().skip(1) {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(repo.path.join("maintenance.lock"))?;
        file.lock()?;
        maintenance.push(file);
    }
    for repo in &journal.repositories {
        for lock in [
            "workspace_store/index.lock",
            "op_heads/heads/lock",
            "submodules/bindings.lock",
        ] {
            let lock = repo.path.join(lock);
            if let Some(parent) = lock.parent() {
                fs::create_dir_all(parent)?;
            }
            locks.push(FileLock::lock(lock)?);
        }
    }
    for workspace in &journal.workspaces {
        let state = workspace.root.join(".kk/working_copy");
        if state.is_dir() {
            locks.push(FileLock::lock(state.join("working_copy.lock"))?);
        }
    }
    if !path.exists() {
        // Repeat inventory while legacy workspace/binding writers are excluded.
        let refreshed = inspect(&repository)?;
        if serde_json::to_vec(&journal.repositories)?
            != serde_json::to_vec(&refreshed.repositories)?
            || serde_json::to_vec(&journal.workspaces)?
                != serde_json::to_vec(&refreshed.workspaces)?
        {
            return Err("Legacy workspace inventory changed; retry migration".into());
        }
        write(&path, &serde_json::to_vec(&journal)?)?;
    }
    let marker = repository.join("store/type");
    let current = fs::read(&marker)?;
    if current != GATE && current != GitBackend::MANAGED_NAME.as_bytes() {
        if !is_legacy_backend(std::str::from_utf8(&current)?) {
            return Err("Unsupported legacy Git backend".into());
        }
        write(&marker, GATE)?;
    }

    let database = repository.join("metadata.db");
    let metadata = if database.exists() {
        // The journal was durable before this file was created. Initialization
        // may have stopped before committing its schema, including after SQLite
        // created a WAL header. Never reinterpret an unknown nonempty schema.
        let connection = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let tables: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        drop(connection);
        if version == 0 && tables == 0 {
            MetadataStore::initialize(&database)?
        } else {
            MetadataStore::load(&database, true)?
        }
    } else {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&database)?;
        file.sync_all()?;
        MetadataStore::initialize(&database)?
    };
    let owner = Arc::new(metadata.session()?);
    let scope = owner.scope(ROOT, ROOT);
    let published = scope.record("owner-migration", b"")? == Some(journal.id.to_vec());
    let _filesystem = owner.lock_filesystem()?;
    if !published {
        if let Some(pending) = owner.pending_preparation()? {
            if pending.intent != journal.id {
                return Err("Unrelated owner preparation during migration".into());
            }
            owner.resume_preparation(pending.token)?;
        } else {
            owner.begin()?;
            if let Err(error) = stage(settings, &mut journal, &owner, &mut locks).await {
                owner.abort();
                return Err(error);
            }
            // Moves are derived only from validated source directories. Persist
            // them before checkpointing, so publication can always be replayed.
            write(&path, &serde_json::to_vec(&journal)?)?;
            scope.set_record("owner-migration", b"", Some(journal.id.to_vec()))?;
            owner.prepare_filesystem(&journal.id)?;
        }
        apply_moves(&mut journal)?;
        owner.commit()?;
    } else {
        apply_moves(&mut journal)?;
    }
    let names = ManagedWorkspaceStore::new(repository.clone(), owner.scope(ROOT, ROOT));
    for workspace in journal
        .workspaces
        .iter()
        .filter(|workspace| workspace.repository == 0)
    {
        let name: WorkspaceNameBuf = workspace.name.clone().into();
        if names.workspace_id(&name)? != Some(workspace.owner) {
            return Err("Published migration workspace identity disagrees with journal".into());
        }
    }
    for (directory, name) in [
        ("op_store", ManagedOpStore::NAME),
        ("op_heads", ManagedOpHeadsStore::NAME),
        ("workspace_store", ManagedWorkspaceStore::NAME),
    ] {
        write(&repository.join(directory).join("type"), name.as_bytes())?;
    }
    for workspace in journal
        .workspaces
        .iter()
        .filter(|workspace| workspace.repository == 0)
    {
        let state = workspace.root.join(".kk/working_copy");
        write(&state.join("owner"), &workspace.owner)?;
        write(
            &state.join("type"),
            LocalWorkingCopy::MANAGED_NAME.as_bytes(),
        )?;
    }
    for repo in journal.repositories.iter().skip(1) {
        write(&repo.path.join("store/type"), b"retired_owner_module_v1")?;
    }
    write(&marker, GitBackend::MANAGED_NAME.as_bytes())?;
    fs::remove_file(&path)?;
    sync_directory(&repository)?;
    Ok(true)
}

fn inspect(repository: &Path) -> Result<Journal> {
    let mut repositories = vec![Repository {
        path: repository.to_owned(),
        parent: None,
        name: String::new(),
        url: String::new(),
    }];
    let mut index = 0;
    while index < repositories.len() {
        let parent = repositories[index].path.clone();
        for (store, expected) in [
            ("store", GitBackend::NAME),
            ("op_store", SimpleOpStore::NAME),
            (
                "op_heads",
                crate::simple_op_heads_store::SimpleOpHeadsStore::NAME,
            ),
            (
                "workspace_store",
                crate::simple_workspace_store::SimpleWorkspaceStore::NAME,
            ),
        ] {
            let marker = match fs::read_to_string(parent.join(store).join("type")) {
                Ok(marker) => marker,
                Err(error)
                    if store == "workspace_store" && error.kind() == io::ErrorKind::NotFound =>
                {
                    // Legacy repositories predate the workspace-store marker.
                    expected.to_owned()
                }
                Err(error) => return Err(error.into()),
            };
            if marker.trim() != expected && !(store == "store" && is_legacy_backend(&marker)) {
                return Err(format!("Unsupported legacy storage type: {store}").into());
            }
            if store == "store" && marker.trim() == crate::shallow::HistoryGraph::STORE_TYPE {
                // Validate while the original marker still requires the graph;
                // the migration gate must not hide a missing completeness record.
                let state = crate::shallow::ShallowState::load(&parent)?;
                if state.graph.is_none() {
                    return Err("Partial history state is missing".into());
                }
            }
        }
        for name in [
            "shallow-journal",
            "unshallow-journal",
            "shallow-fetch-journal",
            "bundle-import-journal",
        ] {
            if parent.join(name).exists() {
                return Err(format!(
                    "Finish interrupted maintenance before conversion: {}",
                    parent.display()
                )
                .into());
            }
        }
        let storage = parent.join("submodules");
        // Inventory is repeated after taking the legacy bindings lock. An
        // otherwise empty store can contain only that lock, including on retry.
        let lock_only = match fs::symlink_metadata(&storage) {
            Ok(metadata) if metadata.is_dir() => {
                let entries =
                    fs::read_dir(&storage)?.collect::<std::result::Result<Vec<_>, _>>()?;
                entries.len() == 1
                    && entries[0].file_name() == "bindings.lock"
                    && entries[0].file_type()?.is_file()
            }
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if !lock_only {
            crate::submodule::storage_directory_in(&parent)?;
        }
        let directory = storage.join("repositories");
        if directory.exists() {
            let mut entries =
                fs::read_dir(&directory)?.collect::<std::result::Result<Vec<_>, _>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                regular_directory(&entry.path())?;
                let child = entry.path().join("repo");
                if !child.exists() {
                    continue;
                }
                crate::submodule::gc::Candidate::load(&child)?;
                let identity: RepositoryIdentity = toml_edit::de::from_str(&fs::read_to_string(
                    entry.path().join("identity.toml"),
                )?)?;
                repositories.push(Repository {
                    path: child,
                    parent: Some(index),
                    name: identity.name,
                    url: identity.url,
                });
            }
        }
        index += 1;
    }
    let root_paths = workspace_paths(repository)?;
    let mut workspaces = Vec::new();
    for (name, root) in root_paths {
        validate_workspace(&root, repository).map_err(|error| {
            format!(
                "Cannot migrate workspace '{name}' at '{}': {error}",
                root.display()
            )
        })?;
        regular_directory(&root.join(".kk/working_copy"))?;
        let namespace = namespace(repository, &name, &root)?;
        workspaces.push(Workspace {
            repository: 0,
            root: root.clone(),
            name,
            namespace,
            owner: namespace,
            owner_root: root,
            parent: None,
            placement: None,
            cached: false,
        });
    }
    if workspaces.is_empty() {
        return Err("Legacy repository has no registered workspaces".into());
    }
    let mut cursor = 0;
    let mut seen = BTreeSet::new();
    while cursor < workspaces.len() {
        let parent = workspaces[cursor].clone();
        let repo = &repositories[parent.repository];
        let directory = repo
            .path
            .join("submodules/workspaces")
            .join(crate::hex_util::encode_hex(&parent.namespace));
        let mut bindings = BTreeMap::<String, (Option<String>, Binding)>::new();
        if directory.join("bindings.toml").exists() {
            let active: BTreeMap<String, Binding> =
                toml_edit::de::from_str(&fs::read_to_string(directory.join("bindings.toml"))?)?;
            for (path, binding) in active {
                crate::repo_path::RepoPath::from_internal_string(&path)?;
                bindings.insert(binding.key.clone(), (Some(path), binding));
            }
        }
        if directory.exists() {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() && entry.path().join("state.toml").exists() {
                    let binding: Binding = toml_edit::de::from_str(&fs::read_to_string(
                        entry.path().join("state.toml"),
                    )?)?;
                    if entry.file_name().to_str() != Some(&binding.key) {
                        return Err("Legacy retained binding key mismatch".into());
                    }
                    bindings
                        .entry(binding.key.clone())
                        .or_insert((None, binding));
                }
            }
        }
        for (_, (placement, binding)) in bindings {
            if !binding.initialized {
                continue;
            }
            let child_path = repo
                .path
                .join("submodules/repositories")
                .join(&binding.key)
                .join("repo");
            let child_index = repositories
                .iter()
                .position(|candidate| candidate.path == child_path)
                .ok_or("Legacy binding has no validated native repository")?;
            let paths = workspace_paths(&child_path)?;
            let cached_path = directory.join(&binding.key).join("working_copy");
            let child_root = paths
                .get(&binding.workspace)
                .cloned()
                .or_else(|| cached_path.is_dir().then_some(cached_path.clone()))
                .ok_or("Legacy initialized child workspace is missing")?;
            regular_directory(&child_root.join(".kk/working_copy"))?;
            validate_workspace(&child_root, &child_path)?;
            if !seen.insert((child_index, binding.workspace.clone())) {
                return Err("Legacy child workspace is bound more than once".into());
            }
            let cached = child_root == cached_path;
            if !cached {
                let relative = placement
                    .as_ref()
                    .ok_or("Retained child has no active placement or cached directory")?;
                if child_root != parent.root.join(relative) {
                    return Err("Legacy child placement disagrees with workspace registry".into());
                }
            }
            let namespace = namespace(&child_path, &binding.workspace, &child_root)?;
            workspaces.push(Workspace {
                repository: child_index,
                root: child_root,
                name: binding.workspace,
                namespace,
                owner: parent.owner,
                owner_root: parent.owner_root.clone(),
                parent: Some(cursor),
                placement,
                cached,
            });
        }
        cursor += 1;
    }
    for (index, repo) in repositories.iter().enumerate().skip(1) {
        for name in workspace_paths(&repo.path)?.keys() {
            if !seen.contains(&(index, name.clone())) {
                return Err(format!("Unbound legacy child workspace: {name}").into());
            }
        }
    }
    for workspace in workspaces
        .iter()
        .filter(|workspace| workspace.repository != 0)
    {
        let source = if workspace.cached {
            workspace.root.clone()
        } else {
            workspace.root.join(".kk")
        };
        #[cfg(unix)]
        let crosses_devices = {
            use std::os::unix::fs::MetadataExt as _;
            fs::metadata(&source)?.dev() != fs::metadata(workspace.owner_root.join(".kk"))?.dev()
        };
        #[cfg(not(unix))]
        let crosses_devices = true;
        if crosses_devices {
            validate_copy_source(&source)?;
        }
    }
    Ok(Journal {
        version: 1,
        id: rand::random(),
        root: repository.to_owned(),
        repositories,
        workspaces,
        moves: Vec::new(),
    })
}

fn workspace_paths(repository: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let bytes = match fs::read(repository.join("workspace_store/index")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return unregistered_root_workspace(repository);
        }
        Err(error) => return Err(error.into()),
    };
    let mut paths = BTreeMap::new();
    for entry in simple_workspace_store::Workspaces::decode(bytes.as_slice())?.workspaces {
        let path =
            crate::file_util::normalize_path(&repository.join(path_from_bytes(&entry.path)?));
        if paths.insert(entry.name, path).is_some() {
            return Err("Duplicate legacy workspace name".into());
        }
    }
    let registered = registered_workspace_names(repository)?;
    for name in &registered {
        if !paths.contains_key(name) {
            return Err(format!("Legacy workspace has no recorded path: {name}").into());
        }
    }
    let mut retained = BTreeMap::new();
    'workspace: for (name, root) in &paths {
        if !registered.contains(name) {
            // Forget leaves path records behind. Missing forgotten workspaces
            // and aliases left by rename have no current checkout to import.
            for path in [root.clone(), root.join(".kk")] {
                match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_dir() => {
                        if path == *root {
                            validate_workspace_root(root)?;
                        }
                    }
                    Ok(_) => {
                        return Err(format!(
                            "Legacy workspace path is not a directory: {}",
                            path.display()
                        )
                        .into());
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue 'workspace,
                    Err(error) => {
                        return Err(format!(
                            "Cannot inspect legacy workspace path '{}': {error}",
                            path.display()
                        )
                        .into());
                    }
                }
            }
            validate_workspace(root, repository)?;
            let checkout = local_working_copy::Checkout::decode(
                fs::read(root.join(".kk/working_copy/checkout"))?.as_slice(),
            )?;
            let actual = if checkout.workspace_name.is_empty() {
                "default"
            } else {
                &checkout.workspace_name
            };
            if actual != name.as_str() {
                if paths.get(actual) == Some(root) {
                    continue;
                }
                return Err(format!(
                    "Legacy workspace '{name}' at '{}' has checkout name '{actual}'",
                    root.display()
                )
                .into());
            }
        }
        retained.insert(name.clone(), root.clone());
    }
    Ok(retained)
}

fn registered_workspace_names(repository: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(repository.join("op_heads/heads"))? {
        let file_name = entry?.file_name();
        let Some(id) = file_name.to_str().and_then(crate::hex_util::decode_hex) else {
            continue;
        };
        if id.len() != 64 {
            return Err("Invalid legacy operation head ID".into());
        }
        if id.iter().all(|byte| *byte == 0) {
            continue;
        }
        let operation = jj_simple_stores::protos::simple_op_store::Operation::decode(
            fs::read(repository.join("op_store/operations").join(file_name))?.as_slice(),
        )?;
        let view =
            crate::simple_op_store::view_from_proto(jj_simple_stores::protos::simple_op_store::View::decode(
                fs::read(
                    repository
                        .join("op_store/views")
                        .join(crate::hex_util::encode_hex(&operation.view_id)),
                )?
                .as_slice(),
            )?)?;
        names.extend(
            view.wc_commit_ids
                .keys()
                .map(|name| name.as_str().to_owned()),
        );
    }
    Ok(names)
}

fn unregistered_root_workspace(repository: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let metadata = repository
        .parent()
        .ok_or("Missing legacy metadata directory")?;
    if repository.file_name().is_none_or(|name| name != "repo")
        || metadata.file_name().is_none_or(|name| name != ".kk")
    {
        return Err("Cannot locate legacy workspace without its workspace index".into());
    }
    let root = metadata
        .parent()
        .ok_or("Missing legacy workspace directory")?;
    validate_workspace(root, repository)?;
    let checkout = local_working_copy::Checkout::decode(
        fs::read(metadata.join("working_copy/checkout"))?.as_slice(),
    )?;
    let name = if checkout.workspace_name.is_empty() {
        "default".to_owned()
    } else {
        checkout.workspace_name
    };

    // Old repositories have no paths for linked workspaces. Do not silently
    // discard them while reconstructing the one path implied by the layout.
    for workspace in registered_workspace_names(repository)? {
        if workspace != name {
            return Err(format!(
                "Legacy workspace has no recorded path: {}; restore its workspace index before \
                 conversion",
                workspace
            )
            .into());
        }
    }
    Ok(BTreeMap::from([(name, root.to_owned())]))
}

fn validate_workspace(root: &Path, repository: &Path) -> Result<()> {
    validate_workspace_location(root, repository)?;
    if fs::read_to_string(root.join(".kk/working_copy/type"))?.trim() != LocalWorkingCopy::NAME {
        return Err("Unsupported legacy working-copy type".into());
    }
    Ok(())
}

fn validate_workspace_root(root: &Path) -> Result<()> {
    if dunce::simplified(&fs::canonicalize(root)?) != dunce::simplified(root) {
        return Err("Legacy workspace path contains a symlink".into());
    }
    Ok(())
}

fn validate_workspace_location(root: &Path, repository: &Path) -> Result<()> {
    validate_workspace_root(root)?;
    let pointer = root.join(".kk/repo");
    let target = if fs::symlink_metadata(&pointer)?.file_type().is_dir() {
        pointer
    } else {
        let bytes = fs::read(&pointer)?;
        root.join(".kk").join(path_from_bytes(&bytes)?)
    };
    if dunce::simplified(&fs::canonicalize(target)?) != dunce::simplified(repository) {
        return Err("Legacy workspace points to a different repository".into());
    }
    Ok(())
}

fn validate_journal(journal: &Journal) -> Result<()> {
    if journal
        .repositories
        .first()
        .is_none_or(|repo| repo.path != journal.root || repo.parent.is_some())
    {
        return Err("Migration journal has no owning repository".into());
    }
    for (index, repo) in journal.repositories.iter().enumerate().skip(1) {
        let parent = repo
            .parent
            .filter(|parent| *parent < index)
            .ok_or("Invalid migration repository ancestry")?;
        let relative = repo.path.strip_prefix(
            journal.repositories[parent]
                .path
                .join("submodules/repositories"),
        )?;
        let parts = relative.components().collect::<Vec<_>>();
        if parts.len() != 2 || parts[1].as_os_str() != "repo" {
            return Err("Migration native store is outside its owner".into());
        }
        crate::submodule::gc::Candidate::load(&repo.path)?;
    }
    let mut roots = BTreeMap::new();
    for workspace in journal
        .workspaces
        .iter()
        .filter(|workspace| workspace.repository == 0)
    {
        validate_workspace_location(&workspace.root, &journal.root)?;
        if workspace.owner == ROOT
            || workspace.root != workspace.owner_root
            || roots.insert(workspace.owner, &workspace.root).is_some()
        {
            return Err("Invalid migration root workspace identity".into());
        }
    }
    for (index, workspace) in journal.workspaces.iter().enumerate() {
        if workspace.repository >= journal.repositories.len()
            || roots.get(&workspace.owner).copied() != Some(&workspace.owner_root)
        {
            return Err("Invalid migration workspace ownership".into());
        }
        if workspace.repository != 0
            && workspace.parent.is_none_or(|parent| {
                parent >= index || journal.workspaces[parent].owner != workspace.owner
            })
        {
            return Err("Invalid migration workspace ancestry".into());
        }
        if let Some(parent_index) = workspace.parent {
            let parent = &journal.workspaces[parent_index];
            let repo = &journal.repositories[workspace.repository];
            if repo.parent != Some(parent.repository) {
                return Err("Migration module ancestry disagrees with workspace ancestry".into());
            }
            let expected = if workspace.cached {
                journal.repositories[parent.repository]
                    .path
                    .join("submodules/workspaces")
                    .join(crate::hex_util::encode_hex(&parent.namespace))
                    .join(
                        repo.path
                            .parent()
                            .and_then(Path::file_name)
                            .ok_or("Missing native repository key")?,
                    )
                    .join("working_copy")
            } else {
                let placement = workspace
                    .placement
                    .as_ref()
                    .ok_or("Missing loaded module placement")?;
                crate::repo_path::RepoPath::from_internal_string(placement)?;
                parent.root.join(placement)
            };
            if workspace.root != expected {
                return Err("Migration child workspace is outside its registered placement".into());
            }
        }
    }
    for movement in &journal.moves {
        let source = journal
            .workspaces
            .iter()
            .find(|workspace| {
                workspace.repository != 0
                    && (movement.from == workspace.root.join(".kk")
                        || (workspace.cached && movement.from == workspace.root))
            })
            .ok_or("Unrecognized migration move source")?;
        let destination_root = if movement.from == source.root {
            source.owner_root.join(".kk/managed-cache/unloaded")
        } else {
            source.owner_root.join(".kk/managed-cache/legacy-metadata")
        };
        let relative = movement.to.strip_prefix(destination_root)?;
        if relative.components().count() != 1
            || relative.to_str().is_none_or(|name| {
                name.len() != 32 || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return Err("Unrecognized migration move destination".into());
        }
        if let Some(copy) = &movement.copy
            && (copy.temporary.parent() != movement.to.parent()
                || copy
                    .temporary
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_none_or(|name| !name.starts_with(".owner-migration-copy-")))
        {
            return Err("Invalid migration copy staging directory".into());
        }
    }
    Ok(())
}

fn namespace(repository: &Path, name: &str, root: &Path) -> Result<Identity> {
    let key = crate::hex_util::encode_hex(&crate::content_hash::blake2b_hash(name));
    let path = repository
        .join("workspace_store/submodule_namespaces")
        .join(key);
    let stored = match fs::read_to_string(path) {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let state = SubmoduleStates::load(root)?.storage_id;
    if stored.is_some() && state.is_some() && stored != state {
        return Err("Legacy workspace namespace disagrees with submodule state".into());
    }
    let id = match stored.or(state) {
        Some(value) => crate::hex_util::decode_hex(&value)
            .ok_or("Invalid workspace namespace")?
            .try_into()
            .map_err(|_| "Invalid workspace namespace length")?,
        None => {
            // Deterministic across the locked preflight and recovery retry.
            let value = crate::content_hash::blake2b_hash(&(
                repository.to_string_lossy().to_string(),
                name.to_owned(),
            ));
            value[..16].try_into().unwrap()
        }
    };
    if id == ROOT {
        return Err("Reserved root workspace identity".into());
    }
    Ok(id)
}

async fn stage(
    settings: &UserSettings,
    journal: &mut Journal,
    owner: &Arc<MetadataSession>,
    locks: &mut Vec<FileLock>,
) -> Result<()> {
    let registry = ManagedModules::new(journal.root.clone(), ROOT, owner.clone());
    let mut ids = vec![ROOT];
    let mut stores = Vec::new();
    for (index, repo) in journal.repositories.iter().enumerate() {
        let id = if let Some(parent) = repo.parent {
            let relative = repo
                .path
                .join("store")
                .strip_prefix(&journal.root)?
                .to_string_lossy()
                .replace('\\', "/");
            registry
                .register_legacy(ids[parent], &repo.name, &repo.url, &relative)?
                .id
        } else {
            ROOT
        };
        if index != 0 {
            ids.push(id);
        }
        let scope = owner.scope(id, ROOT);
        let old = GitBackend::load(&crate::default_backend_factories::git_backend_settings(&settings)?, &repo.path.join("store"))?;
        locks.push(old.stage_legacy_metadata(&scope)?);
        let history = super::owner_history::stage(&repo.path, &scope)?;
        let backend = GitBackend::load_managed(
            &crate::default_backend_factories::git_backend_settings(&settings)?,
            &repo.path.join("store"),
            scope.clone(),
        )?;
        let required = super::owner_history::required_roots(&scope, &history.operation_heads)?;
        backend.retain_legacy_history_roots(&history.commit_roots, &required)?;
        stores.push(Store::new(
            Box::new(backend),
            crate::signing_factory::signer_from_settings(settings)?,
            settings.merge_options()?,
        ));
    }
    let names = ManagedWorkspaceStore::new(journal.root.clone(), owner.scope(ROOT, ROOT));
    let mut moves = Vec::new();
    let mut caches = Vec::new();
    for workspace in &journal.workspaces {
        let id = ids[workspace.repository];
        let scope = owner.scope(id, workspace.owner);
        let state = workspace.root.join(".kk/working_copy");
        if workspace.repository == 0 {
            let name: WorkspaceNameBuf = workspace.name.clone().into();
            names.ensure_workspace_id(&name, Some(workspace.owner))?;
            names.add(&name, &workspace.root)?;
            let (_, imported_name) = LocalWorkingCopy::stage_legacy(&state, &scope)?;
            if imported_name != name {
                return Err("Legacy root checkout name disagrees with registry".into());
            }
        } else {
            let checkout =
                local_working_copy::Checkout::decode(fs::read(state.join("checkout"))?.as_slice())?;
            let checkout_name = if checkout.workspace_name.is_empty() {
                "default"
            } else {
                &checkout.workspace_name
            };
            if checkout_name != workspace.name {
                return Err("Legacy child checkout name disagrees with binding".into());
            }
            let store = &stores[workspace.repository];
            let operations = SimpleOpStore::load(
                &journal.repositories[workspace.repository]
                    .path
                    .join("op_store"),
                RootOperationData {
                    root_commit_id: store.root_commit_id().clone(),
                },
            );
            let operation = operations
                .read_operation(&OperationId::new(checkout.operation_id))
                .await?;
            let view = operations.read_view(&operation.view_id).await?;
            let name: WorkspaceNameBuf = workspace.name.clone().into();
            let pin = view
                .wc_commit_ids
                .get(&name)
                .ok_or("Legacy child operation has no checkout pin")?;
            ManagedModuleWorkingCopy::stage_legacy(
                store,
                &state,
                &scope,
                pin,
                None,
                !workspace.cached,
            )
            .await?;
            if let Some(path) = &workspace.placement {
                let parent =
                    &journal.workspaces[workspace.parent.ok_or("Missing parent workspace")?];
                let modules =
                    ManagedModules::new(journal.root.clone(), workspace.owner, owner.clone());
                modules.place(
                    ids[parent.repository],
                    &crate::repo_path::RepoPathBuf::from_internal_string(path)?,
                    id,
                )?;
            }
            let destination = workspace
                .owner_root
                .join(".kk/managed-cache/legacy-metadata")
                .join(crate::hex_util::encode_hex(&id));
            moves.push(directory_move(workspace.root.join(".kk"), destination)?);
            if workspace.cached {
                caches.push(directory_move(
                    workspace.root.clone(),
                    workspace
                        .owner_root
                        .join(".kk/managed-cache/unloaded")
                        .join(crate::hex_util::encode_hex(&id)),
                )?);
            }
        }
        let old = SubmoduleStates::load(&workspace.root)?;
        let mut imported = SubmoduleStates {
            storage_id: Some(crate::hex_util::encode_hex(&workspace.owner)),
            ..SubmoduleStates::default()
        };
        for (path, state) in &old.modules {
            imported.modules.insert(path.clone(), state.clone());
        }
        imported.save_managed(&scope)?;
    }
    moves.sort_by_key(|movement| std::cmp::Reverse(movement.from.components().count()));
    moves.extend(caches);
    journal.moves = moves;
    Ok(())
}

fn regular_directory(path: &Path) -> Result<()> {
    safe_parents(path)?;
    if !fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(format!("Expected a real directory: {}", path.display()).into());
    }
    Ok(())
}

fn directory_move(from: PathBuf, to: PathBuf) -> Result<Move> {
    regular_directory(&from)?;
    if to.try_exists()? {
        return Err(format!("Migration destination already exists: {}", to.display()).into());
    }
    let identity = FileIdentity::from_symlink_path(&from)?.persistent_id()?;
    Ok(Move {
        from,
        to,
        identity,
        copy: None,
    })
}

fn apply_moves(journal: &mut Journal) -> Result<()> {
    for index in 0..journal.moves.len() {
        let movement = journal.moves[index].clone();
        safe_parents(movement.from.parent().ok_or("Missing source parent")?)?;
        safe_parents(movement.to.parent().ok_or("Missing destination parent")?)?;
        if movement.copy.is_some() {
            copy_move(journal, index)?;
            continue;
        }
        if movement.from.try_exists()? {
            if movement.to.try_exists()?
                || FileIdentity::from_symlink_path(&movement.from)?.persistent_id()?
                    != movement.identity
            {
                return Err("Migration source/destination changed".into());
            }
            let parent = movement.to.parent().ok_or("Missing destination parent")?;
            fs::create_dir_all(parent)?;
            match fs::rename(&movement.from, &movement.to) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                    copy_move(journal, index)?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
            sync_directory(movement.from.parent().ok_or("Missing source parent")?)?;
            sync_directory(parent)?;
        } else if FileIdentity::from_symlink_path(&movement.to)?.persistent_id()?
            != movement.identity
        {
            return Err("Migration move cannot be recovered".into());
        }
    }
    Ok(())
}

fn save_journal(journal: &Journal) -> Result<()> {
    write(&journal.root.join(JOURNAL), &serde_json::to_vec(journal)?)
}

fn copy_move(journal: &mut Journal, index: usize) -> Result<()> {
    let movement = journal.moves[index].clone();
    let parent = movement
        .to
        .parent()
        .ok_or("Missing copy destination parent")?;
    safe_parents(parent)?;
    fs::create_dir_all(parent)?;
    if movement.copy.is_none() {
        if movement.to.try_exists()?
            || FileIdentity::from_symlink_path(&movement.from)?.persistent_id()?
                != movement.identity
        {
            return Err("Migration copy source/destination changed".into());
        }
        // A crash before this directory's identity is journaled can leave only
        // an empty, uniquely named orphan. Never reuse or delete an unproven one.
        let temporary = tempfile::Builder::new()
            .prefix(".owner-migration-copy-")
            .tempdir_in(parent)?
            .keep();
        let identity = FileIdentity::from_symlink_path(&temporary)?.persistent_id()?;
        journal.moves[index].copy = Some(DirectoryCopy {
            temporary,
            identity,
            ready: false,
        });
        save_journal(journal)?;
    }
    let mut copy = journal.moves[index]
        .copy
        .clone()
        .ok_or("Missing copy preparation")?;
    if !copy.ready {
        if movement.to.try_exists()?
            || FileIdentity::from_symlink_path(&movement.from)?.persistent_id()?
                != movement.identity
            || FileIdentity::from_symlink_path(&copy.temporary)?.persistent_id()? != copy.identity
        {
            return Err("Migration copy preparation changed".into());
        }
        clear_directory(&copy.temporary)?;
        copy_directory(&movement.from, &copy.temporary)?;
        sync_directory(&copy.temporary)?;
        sync_directory(parent)?;
        copy.ready = true;
        journal.moves[index].copy = Some(copy.clone());
        save_journal(journal)?;
    }
    if copy.temporary.try_exists()? {
        if movement.to.try_exists()?
            || FileIdentity::from_symlink_path(&copy.temporary)?.persistent_id()? != copy.identity
        {
            return Err("Completed migration copy changed".into());
        }
        fs::rename(&copy.temporary, &movement.to)?;
        sync_directory(parent)?;
    } else if FileIdentity::from_symlink_path(&movement.to)?.persistent_id()? != copy.identity {
        return Err("Published migration copy changed".into());
    }
    if movement.from.try_exists()? {
        if FileIdentity::from_symlink_path(&movement.from)?.persistent_id()? != movement.identity {
            return Err("Migration source replaced before retirement".into());
        }
        clear_directory(&movement.from)?;
        fs::remove_dir(&movement.from)?;
        sync_directory(movement.from.parent().ok_or("Missing copy source parent")?)?;
    }
    Ok(())
}

fn clear_directory(path: &Path) -> Result<()> {
    regular_directory(path)?;
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        permissions.set_mode(permissions.mode() | 0o700);
    }
    #[cfg(not(unix))]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            clear_directory(&entry.path())?;
            fs::remove_dir(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn copy_directory(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_dir() {
        return Err("Migration copy source is not a directory".into());
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&target)?;
            copy_directory(&entry.path(), &target)?;
        } else if kind.is_file() {
            let before = entry.metadata()?;
            fs::copy(entry.path(), &target)?;
            let after = fs::metadata(entry.path())?;
            if before.len() != after.len() || before.modified()? != after.modified()? {
                return Err(
                    "File changed during migration copy; retry with the cache inactive".into(),
                );
            }
            let file = fs::File::open(&target)?;
            file.set_times(fs::FileTimes::new().set_modified(before.modified()?))?;
            file.sync_all()?;
        } else if kind.is_symlink() {
            let link = fs::read_link(entry.path())?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(link, &target)?;
            #[cfg(windows)]
            if entry.path().is_dir() {
                std::os::windows::fs::symlink_dir(link, &target)?;
            } else {
                std::os::windows::fs::symlink_file(link, &target)?;
            }
        } else {
            return Err("Unsupported special file in cached migration directory".into());
        }
    }
    fs::set_permissions(destination, metadata.permissions())?;
    sync_directory(destination)?;
    Ok(())
}

fn validate_copy_source(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            validate_copy_source(&entry.path())?;
        } else if !kind.is_file() && !kind.is_symlink() {
            return Err(format!(
                "Cannot migrate special file across filesystems: {}",
                entry.path().display()
            )
            .into());
        }
    }
    Ok(())
}
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or("Missing file parent")?;
    safe_parents(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    sync_directory(parent)?;
    Ok(())
}

fn safe_parents(path: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        if matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::CurDir
        ) {
            return Err("Migration path is not normalized".into());
        }
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "Migration path is not a real directory: {}",
                    current.display()
                )
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ref_name::WorkspaceName;
    use crate::simple_workspace_store::SimpleWorkspaceStore;
    use crate::workspace::Workspace as WorkingWorkspace;
    use pollster::FutureExt as _;

    #[test]
    fn workspace_location_accepts_absolute_paths_without_verbatim_prefix() -> Result<()> {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?.join("workspace");
        let repository = root.join(".kk/repo");
        fs::create_dir_all(&repository)?;
        validate_workspace_location(dunce::simplified(&root), dunce::simplified(&repository))?;

        #[cfg(unix)]
        {
            let alias = directory.path().join("alias");
            std::os::unix::fs::symlink(&root, &alias)?;
            assert!(validate_workspace_location(&alias, &repository).is_err());
        }

        Ok(())
    }

    #[test_case::test_case(false; "missing_marker")]
    #[test_case::test_case(true; "missing_store")]
    fn migrates_before_workspace_store(remove_store: bool) -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path().to_owned();
        let checkout = fs::read(root.join(".kk/working_copy/checkout"))?;
        drop(repo);
        drop(workspace);
        if remove_store {
            fs::remove_dir_all(repository.join("workspace_store"))?;
        } else {
            fs::remove_file(repository.join("workspace_store/type"))?;
        }
        fs::write(root.join("dirty"), "unrecorded work")?;
        assert!(migrate(&settings, &repository).block_on()?);
        let metadata = MetadataStore::load(&repository.join("metadata.db"), false)?;
        let owner = Arc::new(metadata.session()?);
        let names = ManagedWorkspaceStore::new(repository, owner.scope(ROOT, ROOT));
        assert_eq!(
            names.get_workspace_path(WorkspaceName::DEFAULT)?,
            Some(root.clone())
        );
        let id = names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
        assert_eq!(
            owner.scope(ROOT, id).record("checkout", b"")?,
            Some(checkout)
        );
        assert_eq!(fs::read_to_string(root.join("dirty"))?, "unrecorded work");
        Ok(())
    }

    #[test]
    fn missing_workspace_store_does_not_lose_linked_workspace() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path().to_owned();
        let linked = root.join("linked");
        fs::create_dir(&linked)?;
        let (linked_workspace, linked_repo) = WorkingWorkspace::init_workspace_with_existing_repo(
            &linked,
            &repository,
            &repo,
            crate::default_backend_factories::default_working_copy_factory().as_ref(),
            "other".into(),
            None,
        )
        .block_on()?;
        drop((workspace, repo, linked_workspace, linked_repo));
        fs::remove_dir_all(repository.join("workspace_store"))?;
        let error = migrate(&settings, &repository).block_on().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Legacy workspace has no recorded path: other")
        );
        assert!(!repository.join("metadata.db").exists());
        assert!(!pending(&repository));
        assert_eq!(
            fs::read_to_string(repository.join("store/type"))?,
            GitBackend::NAME
        );
        assert!(linked.join(".kk/working_copy/checkout").is_file());
        Ok(())
    }

    #[test]
    fn migrates_with_obsolete_paths_and_preserves_forgotten_workspaces() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path().to_owned();
        let linked = root.join("linked");
        fs::create_dir(&linked)?;
        let (other, repo) = WorkingWorkspace::init_workspace_with_existing_repo(
            &linked,
            &repository,
            &repo,
            crate::default_backend_factories::default_working_copy_factory().as_ref(),
            "other".into(),
            None,
        )
        .block_on()?;
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .remove_workspace(WorkspaceName::new("other"))
            .block_on()?;
        tx.repo_mut().rebase_descendants().block_on()?;
        tx.commit("forget other").block_on()?;
        let names = SimpleWorkspaceStore::load(&repository.join("workspace_store"))?;
        names.add(WorkspaceName::new("removed"), &root.join("missing"))?;
        names.add(WorkspaceName::new("old-name"), &root)?;
        fs::write(root.join("dirty"), "root draft")?;
        fs::write(linked.join("dirty"), "forgotten draft")?;
        drop((workspace, other, repo));

        assert!(migrate(&settings, &repository).block_on()?);
        let metadata = MetadataStore::load(&repository.join("metadata.db"), false)?;
        let owner = Arc::new(metadata.session()?);
        let names = ManagedWorkspaceStore::new(repository, owner.scope(ROOT, ROOT));
        let paths = names.workspace_paths()?;
        assert_eq!(paths.len(), 2);
        assert_eq!(paths.get(WorkspaceName::DEFAULT), Some(&root));
        assert_eq!(paths.get(WorkspaceName::new("other")), Some(&linked));
        assert_eq!(fs::read_to_string(root.join("dirty"))?, "root draft");
        assert_eq!(fs::read_to_string(linked.join("dirty"))?, "forgotten draft");
        Ok(())
    }

    #[test]
    fn missing_registered_workspace_stops_before_migration() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path().to_owned();
        let linked = root.join("linked");
        fs::create_dir(&linked)?;
        let (other, linked_repo) = WorkingWorkspace::init_workspace_with_existing_repo(
            &linked,
            &repository,
            &repo,
            crate::default_backend_factories::default_working_copy_factory().as_ref(),
            "other".into(),
            None,
        )
        .block_on()?;
        drop((workspace, repo, other, linked_repo));
        fs::remove_dir_all(&linked)?;
        let index = fs::read(repository.join("workspace_store/index"))?;
        let error = migrate(&settings, &repository)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Cannot migrate workspace 'other'"),
            "{error}"
        );
        assert!(error.contains(linked.to_str().unwrap()), "{error}");
        assert!(!pending(&repository));
        assert!(!repository.join("metadata.db").exists());
        assert_eq!(
            fs::read_to_string(repository.join("store/type"))?,
            GitBackend::NAME
        );
        assert_eq!(fs::read(repository.join("workspace_store/index"))?, index);
        Ok(())
    }

    #[test]
    fn forgotten_path_to_foreign_workspace_is_not_discarded() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path().to_owned();
        let foreign = root.join("foreign");
        fs::create_dir(&foreign)?;
        let (other, other_repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &foreign,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let names = SimpleWorkspaceStore::load(&repository.join("workspace_store"))?;
        names.add(WorkspaceName::new("old-name"), &foreign)?;
        drop((workspace, repo, other, other_repo));
        let error = migrate(&settings, &repository)
            .block_on()
            .unwrap_err()
            .to_string();
        assert!(error.contains("different repository"), "{error}");
        assert!(!pending(&repository));
        assert!(!repository.join("metadata.db").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test_case::test_case(false, false; "workspace_symlink")]
    #[test_case::test_case(true, false; "metadata_symlink")]
    #[test_case::test_case(false, true; "ancestor_symlink")]
    fn forgotten_symlink_path_is_not_discarded(
        metadata_link: bool,
        ancestor_link: bool,
    ) -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, repo) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path().to_owned();
        let target = root.join("target");
        fs::create_dir(&target)?;
        let mut recorded = root.join("recorded");
        let link = if ancestor_link {
            fs::create_dir(target.join("worktree"))?;
            let alias = root.join("alias");
            recorded = alias.join("worktree");
            alias
        } else if metadata_link {
            fs::create_dir(&recorded)?;
            recorded.join(".kk")
        } else {
            recorded.clone()
        };
        std::os::unix::fs::symlink(&target, &link)?;
        let names = SimpleWorkspaceStore::load(&repository.join("workspace_store"))?;
        names.add(WorkspaceName::new("old-name"), &recorded)?;
        drop((workspace, repo));
        let error = migrate(&settings, &repository)
            .block_on()
            .unwrap_err()
            .to_string();
        let expected = if ancestor_link {
            "contains a symlink"
        } else {
            "not a directory"
        };
        assert!(error.contains(expected), "{error}");
        assert!(!pending(&repository));
        assert!(!repository.join("metadata.db").exists());
        assert!(fs::symlink_metadata(link)?.file_type().is_symlink());
        Ok(())
    }

    #[test_case::test_case(false; "empty_file")]
    #[test_case::test_case(true; "uncommitted_schema")]
    fn resumes_database_initialization(wal: bool) -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = fs::canonicalize(directory.path())?;
        let settings = UserSettings::from_config_and_home_dir(
            crate::config::StackedConfig::with_defaults(),
            None,
        )?;
        let (workspace, _) = WorkingWorkspace::init_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        )
        .block_on()?;
        let repository = workspace.repo_path();
        let journal = inspect(repository).map_err(|error| io::Error::other(error.to_string()))?;
        save_journal(&journal).map_err(|error| io::Error::other(error.to_string()))?;
        fs::write(repository.join("store/type"), GATE)?;
        let database = repository.join("metadata.db");
        fs::File::create(&database)?;
        if wal {
            let connection = rusqlite::Connection::open(&database)?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE incomplete(id INTEGER);")?;
        }
        assert!(migrate(&settings, repository).block_on()?);
        assert!(!pending(repository));
        Ok(())
    }

    #[test_case::test_case(false; "partial_copy")]
    #[test_case::test_case(true; "partial_retirement")]
    fn resumes_copy_without_losing_source_contents(ready: bool) -> testutils::TestResult {
        let check = || -> Result<()> {
            let directory = testutils::new_temp_dir();
            let root = fs::canonicalize(directory.path())?;
            let source = root.join("source");
            let destination = root.join("destination");
            fs::create_dir_all(source.join("nested"))?;
            fs::write(source.join("one"), "first file")?;
            fs::write(source.join("nested/two"), "second file")?;
            #[cfg(unix)]
            std::os::unix::fs::symlink("nested/two", source.join("link"))?;
            let temporary = tempfile::Builder::new()
                .prefix(".owner-migration-copy-")
                .tempdir_in(&root)?
                .keep();
            let mut movement = directory_move(source.clone(), destination.clone())?;
            movement.copy = Some(DirectoryCopy {
                identity: FileIdentity::from_symlink_path(&temporary)?.persistent_id()?,
                temporary: temporary.clone(),
                ready,
            });
            if ready {
                copy_directory(&source, &temporary)?;
                fs::rename(&temporary, &destination)?;
                fs::remove_file(source.join("one"))?;
            } else {
                fs::write(temporary.join("obsolete-partial-file"), "incomplete")?;
            }
            let mut journal = Journal {
                version: 1,
                id: [1; 16],
                root: root.clone(),
                repositories: Vec::new(),
                workspaces: Vec::new(),
                moves: vec![movement],
            };
            save_journal(&journal)?;
            apply_moves(&mut journal)?;
            apply_moves(&mut journal)?;
            assert!(!source.exists());
            assert_eq!(fs::read_to_string(destination.join("one"))?, "first file");
            assert_eq!(
                fs::read_to_string(destination.join("nested/two"))?,
                "second file"
            );
            assert!(!destination.join("obsolete-partial-file").exists());
            #[cfg(unix)]
            assert_eq!(
                fs::read_link(destination.join("link"))?,
                PathBuf::from("nested/two")
            );
            Ok(())
        };
        check().map_err(|error| io::Error::other(error.to_string()))?;
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn moves_between_filesystems() -> testutils::TestResult {
        use std::os::unix::fs::MetadataExt as _;

        let check = || -> Result<()> {
            let directory = testutils::new_temp_dir();
            let root = fs::canonicalize(directory.path())?;
            let other = tempfile::tempdir_in("/dev/shm")?;
            assert_ne!(
                fs::metadata(&root)?.dev(),
                fs::metadata(other.path())?.dev()
            );
            let source = root.join("source");
            fs::create_dir_all(source.join("nested"))?;
            fs::write(source.join("nested/dirty"), "unrecorded work")?;
            std::os::unix::fs::symlink("nested/dirty", source.join("link"))?;
            let destination = other.path().join("destination");
            let movement = directory_move(source.clone(), destination.clone())?;
            let mut journal = Journal {
                version: 1,
                id: [2; 16],
                root,
                repositories: Vec::new(),
                workspaces: Vec::new(),
                moves: vec![movement],
            };
            save_journal(&journal)?;
            apply_moves(&mut journal)?;
            assert!(journal.moves[0].copy.as_ref().unwrap().ready);
            apply_moves(&mut journal)?;
            assert!(!source.exists());
            assert_eq!(
                fs::read_to_string(destination.join("nested/dirty"))?,
                "unrecorded work"
            );
            assert_eq!(
                fs::read_link(destination.join("link"))?,
                PathBuf::from("nested/dirty")
            );
            Ok(())
        };
        check().map_err(|error| io::Error::other(error.to_string()))?;
        Ok(())
    }

    #[test]
    fn resumes_checkpoint_after_child_metadata_has_moved() -> testutils::TestResult {
        async {
            let directory = testutils::new_temp_dir();
            let root = fs::canonicalize(directory.path())?;
            let settings = UserSettings::from_config_and_home_dir(
                crate::config::StackedConfig::with_defaults(),
                None,
            )?;
            let (workspace, _) = WorkingWorkspace::init_internal_git(
                &settings,
                &root,
                WorkspaceName::DEFAULT,
                gix::hash::Kind::Sha1,
            )
            .await?;
            let repository = workspace.repo_path();
            let child = root.join("child");
            fs::create_dir(&child)?;
            let (child_workspace, child_repo) = WorkingWorkspace::init_internal_git(
                &settings,
                &child,
                WorkspaceName::DEFAULT,
                gix::hash::Kind::Sha1,
            )
            .await?;
            drop(child_workspace);
            drop(child_repo);
            let identity = RepositoryIdentity {
                name: "child".to_owned(),
                url: "source".to_owned(),
            };
            let text = toml_edit::ser::to_string(&identity)?;
            let key = crate::hex_util::encode_hex(&crate::content_hash::blake2b_hash(&text));
            let storage = repository.join("submodules");
            let child_container = storage.join("repositories").join(&key);
            fs::create_dir_all(&child_container)?;
            fs::write(storage.join("format"), "shared-v1\n")?;
            fs::write(child_container.join("identity.toml"), text)?;
            let child_repository = child_container.join("repo");
            fs::rename(child.join(".kk/repo"), &child_repository)?;
            fs::write(child.join(".kk/repo"), child_repository.to_str().unwrap())?;
            SimpleWorkspaceStore::load(&child_repository.join("workspace_store"))?
                .add(WorkspaceName::DEFAULT, &child)?;
            let namespace = namespace(repository, "default", &root)?;
            let bindings = storage
                .join("workspaces")
                .join(crate::hex_util::encode_hex(&namespace));
            fs::create_dir_all(&bindings)?;
            fs::write(
                bindings.join("bindings.toml"),
                format!("[child]\nkey = {key:?}\nworkspace = \"default\"\ninitialized = true\n"),
            )?;
            fs::write(child.join("dirty"), "unrecorded child work")?;
            let mut journal = inspect(repository)?;
            write(&repository.join(JOURNAL), &serde_json::to_vec(&journal)?)?;
            write(&repository.join("store/type"), GATE)?;
            fs::File::create(repository.join("metadata.db"))?;
            let metadata = MetadataStore::initialize(&repository.join("metadata.db"))?;
            let owner = Arc::new(metadata.session()?);
            owner.begin()?;
            let mut locks = Vec::new();
            stage(&settings, &mut journal, &owner, &mut locks).await?;
            write(&repository.join(JOURNAL), &serde_json::to_vec(&journal)?)?;
            owner.scope(ROOT, ROOT).set_record(
                "owner-migration",
                b"",
                Some(journal.id.to_vec()),
            )?;
            owner.prepare_filesystem(&journal.id)?;
            assert_eq!(journal.moves.len(), 1);
            apply_moves(&mut journal)?;
            drop(locks);
            drop(owner);
            drop(metadata);
            assert!(!child.join(".kk").exists());
            assert!(migrate(&settings, repository).await?);
            assert!(!pending(repository));
            assert_eq!(
                fs::read_to_string(child.join("dirty"))?,
                "unrecorded child work"
            );
            assert_eq!(
                fs::read_to_string(repository.join("store/type"))?,
                GitBackend::MANAGED_NAME
            );
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        }
        .block_on()
        .map_err(|error| io::Error::other(error.to_string()))?;
        Ok(())
    }
}
