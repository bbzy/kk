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

//! Git-compatible submodule declarations and workspace-local synchronization.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use bstr::BStr;
use bstr::ByteSlice as _;
use futures::StreamExt as _;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::backend::TreeId;
use crate::backend::TreeValue;
use crate::git;
use crate::matchers::EverythingMatcher;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::merged_tree::all_tree_entries;
use crate::object_id::ObjectId as _;
use crate::ref_name::WorkspaceNameBuf;
use crate::repo::Repo;
use crate::repo_path::RepoPathBuf;
use crate::simple_workspace_store::SimpleWorkspaceStore;
use crate::workspace::DefaultWorkspaceLoaderFactory;
use crate::workspace::WorkspaceLoaderFactory as _;
use crate::workspace::workspace_metadata_dir;
use crate::workspace_store::WorkspaceStore as _;

pub mod gc;
pub mod managed;
pub mod managed_adoption;
pub mod managed_filesystem;
pub mod managed_gc;
pub mod managed_inputs;
pub mod managed_remote;
pub mod managed_shallow;
pub mod managed_state;
pub mod managed_update;
pub mod managed_working_copy;
mod state;

pub use self::state::SubmoduleStateMap;

/// An invalid declaration or failed local submodule operation.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct SubmoduleError(pub String);

impl From<crate::workspace::WorkspaceLoadError> for SubmoduleError {
    fn from(error: crate::workspace::WorkspaceLoadError) -> Self {
        Self(error.to_string())
    }
}

impl From<io::Error> for SubmoduleError {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

/// A declaration in a Git-compatible `.gitmodules` file.
#[derive(Clone, Debug)]
pub struct Submodule {
    /// Logical name of the declaration.
    pub name: String,
    /// Path relative to the containing workspace.
    pub path: RepoPathBuf,
    /// Source repository URL, possibly relative to the parent's remote.
    pub url: String,
}

/// Collects historical submodule pins from trees in one repository.
/// Shared directory trees are scanned only once, including merged tree states.
#[derive(Default)]
pub struct PinCollector {
    visited_trees: HashSet<Merge<TreeId>>,
    pins: BTreeSet<CommitId>,
}

impl PinCollector {
    /// Adds pins from a snapshot without rescanning previously visited trees.
    pub async fn collect(&mut self, tree: &MergedTree) -> BackendResult<()> {
        let store = tree.store();
        let mut pending = vec![(RepoPathBuf::root(), tree.tree_ids().clone())];
        let mut visited = HashSet::new();
        let mut pins = BTreeSet::new();
        while let Some((dir, ids)) = pending.pop() {
            if self.visited_trees.contains(&ids) || !visited.insert(ids.clone()) {
                continue;
            }

            let trees = ids
                .try_map_async(|id| store.get_tree(dir.clone(), id))
                .await?;
            for (name, values) in all_tree_entries(&trees) {
                let subtree_ids = values.try_map(|value| match value {
                    Some(TreeValue::Tree(id)) => Ok(id.clone()),
                    None => Ok(store.empty_tree_id().clone()),
                    Some(_) => Err(()),
                });
                if let Ok(ids) = subtree_ids {
                    pending.push((dir.join(name), ids));
                } else {
                    for value in values.iter().flatten() {
                        match value {
                            TreeValue::GitSubmodule(id) => {
                                pins.insert(id.clone());
                            }
                            TreeValue::Tree(id) => {
                                pending.push((dir.join(name), Merge::resolved(id.clone())))
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        self.visited_trees.extend(visited);
        self.pins.extend(pins);
        Ok(())
    }

    /// Returns every collected pin, including historical conflict terms.
    pub fn into_pins(self) -> BTreeSet<CommitId> {
        self.pins
    }
}

/// A parsed modules file retaining comments and unrelated configuration.
pub struct ModulesFile {
    config: gix::config::File,
    modules: OnceLock<Vec<Submodule>>,
}

#[derive(Default)]
struct ModulePaths {
    terminal: bool,
    children: BTreeMap<String, Self>,
}

impl ModulePaths {
    fn insert(&mut self, path: &RepoPathBuf) -> bool {
        let mut node = self;
        for component in path.as_internal_file_string().split('/') {
            if node.terminal {
                return false;
            }
            node = node.children.entry(component.to_owned()).or_default();
        }
        if node.terminal || !node.children.is_empty() {
            return false;
        }

        node.terminal = true;
        true
    }
}

impl ModulesFile {
    /// Parses modules without following Git configuration includes.
    pub fn parse(bytes: &[u8]) -> Result<Self, SubmoduleError> {
        let config = Self::parse_config(bytes)?;
        let file = Self {
            config,
            modules: OnceLock::new(),
        };
        file.validated_modules()?;
        Ok(file)
    }

    fn parse_config(bytes: &[u8]) -> Result<gix::config::File, SubmoduleError> {
        gix::config::File::from_bytes_no_includes(
            bytes,
            gix::config::file::Metadata::from(gix::config::Source::Api),
            Default::default(),
        )
        .map_err(|err| SubmoduleError(format!("Invalid .gitmodules: {err}")))
    }

    /// Discovers optional module contents without making declarations a prerequisite
    /// for transferring or observing the containing snapshot.
    pub fn discover(bytes: &[u8]) -> Vec<Submodule> {
        let Ok(config) = Self::parse_config(bytes) else {
            return Vec::new();
        };
        let mut distinct = HashSet::new();
        let modules: Vec<_> = config
            .sections_by_name("submodule")
            .into_iter()
            .flatten()
            .filter_map(|section| Self::declaration(section).ok())
            .filter(|m| {
                !m.name.is_empty()
                    && !m.url.is_empty()
                    && distinct.insert((m.name.clone(), m.path.clone(), m.url.clone()))
            })
            .collect();
        let mut names = HashSet::new();
        let mut ambiguous_names = HashSet::new();
        let mut paths = HashSet::<&crate::repo_path::RepoPath>::new();
        let mut ambiguous_paths = HashSet::<&crate::repo_path::RepoPath>::new();
        for module in &modules {
            if !names.insert(module.name.as_str()) {
                ambiguous_names.insert(module.name.as_str());
            }
            if !paths.insert(module.path.as_ref()) {
                ambiguous_paths.insert(module.path.as_ref());
            }
        }
        for module in &modules {
            for ancestor in module.path.ancestors().skip(1) {
                if paths.contains(ancestor) {
                    ambiguous_paths.insert(ancestor);
                    ambiguous_paths.insert(module.path.as_ref());
                }
            }
        }
        modules
            .iter()
            .filter(|m| {
                !ambiguous_names.contains(m.name.as_str())
                    && !ambiguous_paths.contains(m.path.as_ref())
            })
            .cloned()
            .collect()
    }

    /// Reads optional working-copy declarations without following a symlink.
    pub fn discover_in(root: &Path) -> Result<Vec<Submodule>, SubmoduleError> {
        let path = root.join(".gitmodules");
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => Ok(Self::discover(&fs::read(path)?)),
            Ok(_) => Ok(Vec::new()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    /// Loads the working-copy file; an absent file represents no declarations.
    pub fn load(root: &Path) -> Result<Self, SubmoduleError> {
        let path = root.join(".gitmodules");
        let bytes = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => fs::read(path)?,
            Ok(_) => return Err(SubmoduleError(".gitmodules must be a regular file".into())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err.into()),
        };
        Self::parse(&bytes)
    }

    /// Returns validated, non-overlapping declarations in file order.
    pub fn modules(&self) -> Result<Vec<Submodule>, SubmoduleError> {
        self.validated_modules().cloned()
    }

    fn validated_modules(&self) -> Result<&Vec<Submodule>, SubmoduleError> {
        if let Some(modules) = self.modules.get() {
            return Ok(modules);
        }
        let modules = self.parse_modules()?;
        drop(self.modules.set(modules));
        Ok(self.modules.get().expect("declarations initialized"))
    }

    fn declaration(
        section: gix::config::file::SectionRef<'_>,
    ) -> Result<Submodule, SubmoduleError> {
        let name = section
            .header()
            .subsection_name()
            .ok_or_else(|| SubmoduleError("Submodule declaration has no name".into()))?
            .to_str()
            .map_err(|err| SubmoduleError(err.to_string()))?
            .to_owned();
        let value = |key: &str| -> Result<String, SubmoduleError> {
            section
                .value(key)
                .ok_or_else(|| SubmoduleError(format!("Submodule {name:?} has no {key}")))?
                .to_str()
                .map(str::to_owned)
                .map_err(|err| SubmoduleError(err.to_string()))
        };
        let path_string = value("path")?;
        let path = validate_path(&path_string)?;
        let url = value("url")?;
        Ok(Submodule { name, path, url })
    }

    fn parse_modules(&self) -> Result<Vec<Submodule>, SubmoduleError> {
        let mut modules: Vec<Submodule> = Vec::new();
        let mut names = HashSet::new();
        let mut paths = ModulePaths::default();
        for section in self
            .config
            .sections_by_name("submodule")
            .into_iter()
            .flatten()
        {
            let Submodule { name, path, url } = Self::declaration(section)?;
            if url.is_empty() || !names.insert(name.clone()) || !paths.insert(&path) {
                return Err(SubmoduleError(format!(
                    "Duplicate, overlapping, or invalid submodule {name:?}"
                )));
            }
            modules.push(Submodule { name, path, url });
        }
        Ok(modules)
    }

    /// Adds a declaration using its path as the logical name.
    pub fn add(&mut self, path: &RepoPathBuf, url: &str) -> Result<(), SubmoduleError> {
        self.modules.take();
        let name = path.as_internal_file_string();
        let mut section = self
            .config
            .new_section("submodule", Some(name.into()))
            .map_err(|err| SubmoduleError(err.to_string()))?;
        section
            .push("path", Some(BStr::new(name)))
            .map_err(|err| SubmoduleError(err.to_string()))?;
        section
            .push("url", Some(BStr::new(url)))
            .map_err(|err| SubmoduleError(err.to_string()))?;
        self.validated_modules()?;
        Ok(())
    }

    /// Removes one declaration, retaining unrelated sections.
    pub fn remove(&mut self, name: &str) {
        self.modules.take();
        self.config.remove_section("submodule", name);
    }

    /// Serializes the retained Git configuration.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.config.to_bstring().into()
    }
}

/// Rejects paths which cannot safely contain a child workspace.
pub fn validate_path(path: &str) -> Result<RepoPathBuf, SubmoduleError> {
    if path.is_empty()
        || path == ".gitmodules"
        || path.contains('\\')
        || path.contains(':')
        || path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".." | ".kk" | ".jj" | ".git"))
    {
        return Err(SubmoduleError(format!("Unsafe submodule path {path:?}")));
    }
    RepoPathBuf::from_internal_string(path).map_err(|err| SubmoduleError(err.to_string()))
}

/// Resolves a child path, refusing symlinked parent components and Git layouts.
pub fn child_path(root: &Path, path: &RepoPathBuf) -> Result<PathBuf, SubmoduleError> {
    validate_path(path.as_internal_file_string())?;
    let mut disk = root.to_owned();
    for part in path.as_internal_file_string().split('/') {
        disk.push(part);
        match fs::symlink_metadata(&disk) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(SubmoduleError(format!(
                    "Submodule path is not a directory: {}",
                    disk.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    if fs::symlink_metadata(disk.join(".git")).is_ok()
        && !crate::workspace::has_workspace_metadata(&disk)
        && !crate::workspace::has_virtual_git(&disk)
    {
        return Err(SubmoduleError(format!(
            "Ordinary Git submodule at {} is unsupported; migrate it to kk separately",
            disk.display()
        )));
    }
    if fs::symlink_metadata(disk.join(".jj")).is_ok() && !workspace_metadata_dir(&disk).is_dir() {
        return Err(SubmoduleError(format!(
            "Jujutsu submodule metadata at {} is unsupported; migrate it to .kk separately",
            disk.display()
        )));
    }

    if fs::symlink_metadata(workspace_metadata_dir(&disk)).is_ok_and(|metadata| !metadata.is_dir())
    {
        return Err(SubmoduleError(format!(
            "Submodule metadata must be a directory: {}",
            disk.display()
        )));
    }
    Ok(disk)
}

/// Initializes a persistent workspace namespace without changing revision state.
pub fn ensure_storage(root: &Path) -> Result<(), SubmoduleError> {
    let directory = storage_directory(root)?;
    let owner = DefaultWorkspaceLoaderFactory.create(root)?;
    let _storage_lock = crate::lock::FileLock::lock(owner.repo_path().join("submodules.lock"))
        .map_err(|err| SubmoduleError(err.to_string()))?;
    storage_directory(root)?;
    fs::create_dir_all(&directory)?;
    if !directory.join("format").exists() {
        write_atomic(&directory.join("format"), b"shared-v1\n")?;
    }
    let _lock = crate::lock::FileLock::lock(
        workspace_metadata_dir(root).join("working_copy/working_copy.lock"),
    )
    .map_err(|err| SubmoduleError(err.to_string()))?;
    let mut states = SubmoduleStates::load(root)?;
    let loader = DefaultWorkspaceLoaderFactory
        .create(root)
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let repository = fs::canonicalize(loader.repo_path())?;
    let store = SimpleWorkspaceStore::load(&repository.join("workspace_store"))
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let name = store
        .entries()
        .map_err(|err| SubmoduleError(err.to_string()))?
        .into_iter()
        .find(|(_, path)| crate::file_util::normalize_path(&repository.join(path)) == root)
        .map(|(name, _)| name)
        .ok_or_else(|| SubmoduleError("Submodule owner workspace is not registered".into()))?;
    let id = store
        .submodule_namespace(&name, states.storage_id.as_deref())
        .map_err(|err| SubmoduleError(err.to_string()))?;
    if states.storage_id.as_ref() != Some(&id) {
        states.storage_id = Some(id);
        states.save(root)?;
    }
    Ok(())
}

fn validate_directory(path: &Path) -> Result<bool, SubmoduleError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(SubmoduleError(format!(
            "Invalid submodule storage directory: {}",
            path.display()
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Shared submodule storage belonging to the parent repository.
pub fn storage_directory(root: &Path) -> Result<PathBuf, SubmoduleError> {
    let owner = DefaultWorkspaceLoaderFactory.create(root)?;
    storage_directory_in(&fs::canonicalize(owner.repo_path())?)
}

pub(crate) fn storage_directory_in(repository: &Path) -> Result<PathBuf, SubmoduleError> {
    let directory = repository.join("submodules");
    if validate_directory(&directory)? {
        match fs::read_to_string(directory.join("format")) {
            Ok(format) if format == "shared-v1\n" => {}
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && fs::read_dir(&directory)?.next().is_none() => {}
            _ => {
                return Err(SubmoduleError(
                    "Unsupported submodule storage layout; legacy submodule storage is not \
                     migrated or modified"
                        .into(),
                ));
            }
        }
    }
    Ok(directory)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct RepositoryIdentity {
    name: String,
    url: String,
}

/// One owner's placement in a shared child repository.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubmoduleBinding {
    key: String,
    /// Unique workspace name in the shared child repository.
    #[serde(deserialize_with = "deserialize_workspace_name")]
    pub workspace: WorkspaceNameBuf,
    /// Whether this binding has completed its first checkout.
    pub initialized: bool,
    /// Last retained checkout when a workspace has been removed.
    pub checkout: Option<String>,
}

/// One command's snapshot of an owner's bindings and shared storage location.
pub struct SubmoduleBindings {
    directory: PathBuf,
    entries: BTreeMap<String, SubmoduleBinding>,
}

impl SubmoduleBindings {
    /// Reads binding metadata once, without retaining it across commands.
    pub fn load(root: &Path, states: &SubmoduleStates) -> Result<Self, SubmoduleError> {
        let directory = storage_directory(root)?;
        let entries = if let Some(id) = &states.storage_id {
            load_bindings(&bindings_path_in(&directory, id)?)?
        } else {
            BTreeMap::new()
        };
        Ok(Self { directory, entries })
    }

    /// Checks the declared source against this command's binding snapshot.
    pub fn matches_declaration(
        &self,
        module: &Submodule,
        url: &str,
    ) -> Result<bool, SubmoduleError> {
        let Some(binding) = self.entries.get(module.path.as_internal_file_string()) else {
            return Ok(false);
        };
        matches_binding(binding, module, url)
    }

    /// Returns the owned repository and the pointer bytes used to validate it.
    pub fn validated_repository(
        &self,
        path: &RepoPathBuf,
        disk: &Path,
    ) -> Result<(PathBuf, Vec<u8>), SubmoduleError> {
        let binding = self
            .entries
            .get(path.as_internal_file_string())
            .ok_or_else(|| {
                SubmoduleError(format!("Submodule has no workspace binding: {path:?}"))
            })?;
        validate_key(&binding.key)?;
        let repository = repository_path_for_key(&self.directory, &binding.key)?;
        #[cfg(unix)]
        if let Some((true, pointer)) = repository_identity_matches(&repository, disk) {
            return Ok((repository, pointer));
        }
        validate_repository(&repository, disk)?;
        let pointer = fs::read(workspace_metadata_dir(disk).join("repo"))?;
        Ok((repository, pointer))
    }
}

fn deserialize_workspace_name<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<WorkspaceNameBuf, D::Error> {
    Ok(String::deserialize(deserializer)?.into())
}

fn validate_key(key: &str) -> Result<(), SubmoduleError> {
    if key.len() != 128 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(SubmoduleError("Invalid submodule repository key".into()));
    }
    Ok(())
}

fn bindings_path(root: &Path) -> Result<PathBuf, SubmoduleError> {
    let id = SubmoduleStates::load(root)?
        .storage_id
        .ok_or_else(|| SubmoduleError("Submodule storage is not initialized".into()))?;
    bindings_path_in(&storage_directory(root)?, &id)
}

fn bindings_path_in(storage: &Path, id: &str) -> Result<PathBuf, SubmoduleError> {
    if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(SubmoduleError("Invalid submodule workspace ID".into()));
    }
    let workspaces = storage.join("workspaces");
    validate_directory(&workspaces)?;
    let directory = workspaces.join(id);
    validate_directory(&directory)?;
    Ok(directory.join("bindings.toml"))
}

fn bindings(root: &Path) -> Result<BTreeMap<String, SubmoduleBinding>, SubmoduleError> {
    let states = SubmoduleStates::load(root)?;
    let Some(id) = &states.storage_id else {
        return Ok(BTreeMap::new());
    };
    load_bindings(&bindings_path_in(&storage_directory(root)?, id)?)
}

fn load_bindings(path: &Path) -> Result<BTreeMap<String, SubmoduleBinding>, SubmoduleError> {
    match fs::read_to_string(path) {
        Ok(text) => toml_edit::de::from_str(&text)
            .map_err(|err| SubmoduleError(format!("Invalid submodule bindings: {err}"))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err.into()),
    }
}

fn save_bindings(
    root: &Path,
    bindings: &BTreeMap<String, SubmoduleBinding>,
) -> Result<(), SubmoduleError> {
    let path = bindings_path(root)?;
    fs::create_dir_all(path.parent().expect("bindings have parent"))?;
    for binding in bindings.values() {
        validate_key(&binding.key)?;
        let directory = path
            .parent()
            .expect("bindings have parent")
            .join(&binding.key);
        validate_directory(&directory)?;
        fs::create_dir_all(&directory)?;
        let text =
            toml_edit::ser::to_string(binding).map_err(|err| SubmoduleError(err.to_string()))?;
        write_atomic(&directory.join("state.toml"), text.as_bytes())?;
    }
    let text =
        toml_edit::ser::to_string(bindings).map_err(|err| SubmoduleError(err.to_string()))?;
    write_atomic(&path, text.as_bytes())
}

/// Returns the explicitly registered binding, never another workspace's checkout.
pub fn binding(root: &Path, path: &RepoPathBuf) -> Result<SubmoduleBinding, SubmoduleError> {
    let binding = bindings(root)?
        .remove(path.as_internal_file_string())
        .ok_or_else(|| SubmoduleError(format!("Submodule has no workspace binding: {path:?}")))?;
    validate_key(&binding.key)?;
    Ok(binding)
}

/// Checks whether this path already has an explicit workspace binding.
pub fn has_binding(root: &Path, path: &RepoPathBuf) -> Result<bool, SubmoduleError> {
    Ok(bindings(root)?.contains_key(path.as_internal_file_string()))
}

/// Checks the declared source without changing a loaded binding.
pub fn matches_declaration(
    root: &Path,
    module: &Submodule,
    url: &str,
) -> Result<bool, SubmoduleError> {
    if !has_binding(root, &module.path)? {
        return Ok(false);
    }
    matches_binding(&binding(root, &module.path)?, module, url)
}

fn matches_binding(
    binding: &SubmoduleBinding,
    module: &Submodule,
    url: &str,
) -> Result<bool, SubmoduleError> {
    validate_key(&binding.key)?;
    let identity = RepositoryIdentity {
        name: module.name.clone(),
        url: url.to_owned(),
    };
    let text =
        toml_edit::ser::to_string(&identity).map_err(|err| SubmoduleError(err.to_string()))?;
    Ok(binding.key == crate::hex_util::encode_hex(&crate::content_hash::blake2b_hash(&text)))
}

/// Associates a declaration and resolved source with a shared repository.
pub fn bind(root: &Path, module: &Submodule, url: &str) -> Result<(), SubmoduleError> {
    ensure_storage(root)?;
    let directory = storage_directory(root)?;
    let _lock = crate::lock::FileLock::lock(directory.join("bindings.lock"))
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let identity = RepositoryIdentity {
        name: module.name.clone(),
        url: url.to_owned(),
    };
    let text =
        toml_edit::ser::to_string(&identity).map_err(|err| SubmoduleError(err.to_string()))?;
    let key = crate::hex_util::encode_hex(&crate::content_hash::blake2b_hash(&text));
    let mut placements = bindings(root)?;
    let path = module.path.as_internal_file_string();
    if let Some(previous) = placements.get(path) {
        if previous.key == key {
            return Ok(());
        }
        if workspace_metadata_dir(&child_path(root, &module.path)?).exists() {
            return Err(SubmoduleError(format!(
                "Submodule source changed at {path}; unload it before loading the new declaration"
            )));
        }
    }
    // A declaration can move, but cannot acquire a second live placement in one owner.
    let previous_path = placements
        .iter()
        .find(|(_, binding)| binding.key == key)
        .map(|(path, _)| path.clone());
    let placement = if let Some(previous_path) = previous_path {
        let previous = validate_path(&previous_path)?;
        if workspace_metadata_dir(&child_path(root, &previous)?).exists() {
            return Err(SubmoduleError(format!(
                "Submodule is still loaded at {previous_path}; unload it before loading {path}"
            )));
        }
        placements.remove(&previous_path).expect("found binding")
    } else {
        let state = bindings_path(root)?
            .parent()
            .expect("bindings have parent")
            .join(&key)
            .join("state.toml");
        match fs::read_to_string(state) {
            Ok(text) => toml_edit::de::from_str(&text)
                .map_err(|err| SubmoduleError(format!("Invalid binding state: {err}")))?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let id = SubmoduleStates::load(root)?
                    .storage_id
                    .expect("initialized storage");
                SubmoduleBinding {
                    key: key.clone(),
                    workspace: format!("owner-{id}").into(),
                    initialized: false,
                    checkout: None,
                }
            }
            Err(err) => return Err(err.into()),
        }
    };
    if placement.key != key {
        return Err(SubmoduleError("Submodule binding identity mismatch".into()));
    }
    validate_directory(&directory.join("repositories"))?;
    let repository = directory.join("repositories").join(&key);
    validate_directory(&repository)?;
    fs::create_dir_all(&repository)?;
    let identity_path = repository.join("identity.toml");
    if identity_path.exists() {
        if fs::read_to_string(&identity_path)? != text {
            return Err(SubmoduleError(
                "Submodule repository identity mismatch".into(),
            ));
        }
    } else {
        write_atomic(&identity_path, text.as_bytes())?;
    }
    placements.insert(path.to_owned(), placement);
    save_bindings(root, &placements)
}

/// Records successful initialization for this binding only.
pub fn finish_binding(
    root: &Path,
    path: &RepoPathBuf,
    workspace: &crate::ref_name::WorkspaceName,
    commit: &CommitId,
) -> Result<(), SubmoduleError> {
    let repository = repository_path(root, path)?;
    finish_workspace_binding(root, &repository, workspace, commit)
}

/// Retains the latest checkout, including a cached placement no longer declared.
pub fn finish_workspace_binding(
    root: &Path,
    repository: &Path,
    workspace: &crate::ref_name::WorkspaceName,
    commit: &CommitId,
) -> Result<(), SubmoduleError> {
    let directory = storage_directory(root)?;
    let relative = repository
        .strip_prefix(directory.join("repositories"))
        .map_err(|_| SubmoduleError("Child repository is outside shared storage".into()))?;
    let key = relative
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| SubmoduleError("Invalid shared repository path".into()))?;
    validate_key(key)?;
    let _lock = crate::lock::FileLock::lock(directory.join("bindings.lock"))
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let state_path = bindings_path(root)?
        .parent()
        .expect("bindings have parent")
        .join(key)
        .join("state.toml");
    let mut placement: SubmoduleBinding =
        toml_edit::de::from_str(&fs::read_to_string(&state_path)?)
            .map_err(|err| SubmoduleError(format!("Invalid binding state: {err}")))?;
    placement.workspace = workspace.to_owned();
    placement.initialized = true;
    placement.checkout = Some(commit.hex());
    let mut placements = bindings(root)?;
    for current in placements.values_mut().filter(|current| current.key == key) {
        *current = placement.clone();
    }
    save_bindings(root, &placements)?;
    let text =
        toml_edit::ser::to_string(&placement).map_err(|err| SubmoduleError(err.to_string()))?;
    write_atomic(&state_path, text.as_bytes())
}

/// Serializes lifecycle changes to a shared repository across owner workspaces.
pub fn lock_binding(
    root: &Path,
    path: &RepoPathBuf,
) -> Result<crate::lock::FileLock, SubmoduleError> {
    let repository = repository_path(root, path)?;
    crate::lock::FileLock::lock(
        repository
            .parent()
            .expect("repository has parent")
            .join("lifecycle.lock"),
    )
    .map_err(|err| SubmoduleError(err.to_string()))
}

/// Stable shared kk repository metadata; its Git backend stays internal and bare.
pub fn repository_path(root: &Path, path: &RepoPathBuf) -> Result<PathBuf, SubmoduleError> {
    let binding = binding(root, path)?;
    repository_path_for_key(&storage_directory(root)?, &binding.key)
}

fn repository_path_for_key(storage: &Path, key: &str) -> Result<PathBuf, SubmoduleError> {
    let repositories = storage.join("repositories");
    validate_directory(&repositories)?;
    let directory = repositories.join(key);
    validate_directory(&directory)?;
    let repository = directory.join("repo");
    validate_directory(&repository)?;
    Ok(repository)
}

/// Working-copy cache for this owner binding, separate from shared objects.
pub fn working_copy_cache_path(root: &Path, path: &RepoPathBuf) -> Result<PathBuf, SubmoduleError> {
    let binding = binding(root, path)?;
    let directory = bindings_path(root)?
        .parent()
        .expect("bindings have parent")
        .join(binding.key);
    validate_directory(&directory)?;
    Ok(directory.join("working_copy"))
}

/// Lists cached workspaces, including placements whose declarations were removed.
pub fn cached_working_copies(root: &Path) -> Result<Vec<PathBuf>, SubmoduleError> {
    if SubmoduleStates::load(root)?.storage_id.is_none() {
        return Ok(Vec::new());
    }
    let directory = bindings_path(root)?;
    let directory = directory.parent().expect("bindings have parent");
    let mut children = Vec::new();
    if validate_directory(directory)? {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let cache = entry.path().join("working_copy");
            if validate_directory(&cache)? {
                if !workspace_metadata_dir(&cache).is_dir() {
                    return Err(SubmoduleError(format!(
                        "Cached submodule has no kk metadata: {}",
                        cache.display()
                    )));
                }
                children.push(cache);
            }
        }
    }
    Ok(children)
}

/// Checks for an initialized cached working copy without following symlinks.
pub fn has_cached_working_copy(root: &Path, path: &RepoPathBuf) -> Result<bool, SubmoduleError> {
    if !bindings(root)?.contains_key(path.as_internal_file_string()) {
        return Ok(false);
    }
    let cache = working_copy_cache_path(root, path)?;
    if !validate_directory(cache.parent().expect("cache has parent"))?
        || !validate_directory(&cache)?
    {
        return Ok(false);
    }
    if !binding(root, path)?.initialized {
        return Ok(false);
    }
    if !workspace_metadata_dir(&cache).is_dir() {
        return Err(SubmoduleError(format!(
            "Cached submodule has no kk metadata: {}",
            cache.display()
        )));
    }
    Ok(true)
}

struct WorkspaceLink {
    repository: PathBuf,
    name: WorkspaceNameBuf,
    root: PathBuf,
}

/// Lists permanent descendant repositories, including those without a working copy.
pub fn stored_repositories(repository: &Path) -> Result<Vec<PathBuf>, SubmoduleError> {
    let mut repositories = Vec::new();
    let children = repository.join("submodules/repositories");
    if validate_directory(&children)? {
        for entry in fs::read_dir(children)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                return Err(SubmoduleError("Invalid shared submodule storage".into()));
            }
            let child_repo = entry.path().join("repo");
            if validate_directory(&child_repo)? {
                repositories.push(child_repo.clone());
                repositories.extend(stored_repositories(&child_repo)?);
            }
        }
    }
    Ok(repositories)
}

fn workspace_links(repository: &Path) -> Result<Vec<WorkspaceLink>, SubmoduleError> {
    let store = SimpleWorkspaceStore::load(&repository.join("workspace_store"))
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let mut links = store
        .entries()
        .map_err(|err| SubmoduleError(err.to_string()))?
        .into_iter()
        .map(|(name, root)| WorkspaceLink {
            repository: repository.to_owned(),
            name,
            root: crate::file_util::normalize_path(&repository.join(root)),
        })
        .collect::<Vec<_>>();
    for link in &links {
        if workspace_metadata_dir(&link.root).is_dir() {
            let loader = DefaultWorkspaceLoaderFactory
                .create(&link.root)
                .map_err(|err| SubmoduleError(err.to_string()))?;
            if fs::canonicalize(loader.repo_path())? != repository {
                return Err(SubmoduleError(format!(
                    "Registered submodule workspace points to another repository: {}",
                    link.root.display()
                )));
            }
        }
    }
    for child in stored_repositories(repository)? {
        // stored_repositories already walks descendants.
        let store = SimpleWorkspaceStore::load(&child.join("workspace_store"))
            .map_err(|err| SubmoduleError(err.to_string()))?;
        for (name, root) in store
            .entries()
            .map_err(|err| SubmoduleError(err.to_string()))?
        {
            links.push(WorkspaceLink {
                root: crate::file_util::normalize_path(&child.join(root)),
                repository: child.clone(),
                name,
            });
        }
    }
    Ok(links)
}

fn rebase_path(path: &Path, from: &Path, to: &Path) -> PathBuf {
    path.strip_prefix(from)
        .map(|relative| to.join(relative))
        .unwrap_or_else(|_| path.to_owned())
}

fn write_repository_pointer(root: &Path, repository: &Path) -> Result<(), SubmoduleError> {
    let pointer = crate::file_util::relative_path(&workspace_metadata_dir(root), repository);
    let pointer = crate::file_util::slash_path(&pointer);
    let bytes =
        crate::file_util::path_to_bytes(&pointer).map_err(|err| SubmoduleError(err.to_string()))?;
    write_atomic(&workspace_metadata_dir(root).join("repo"), bytes)
}

fn update_workspace_links(
    links: &[WorkspaceLink],
    from: &Path,
    to: &Path,
    repository_moved: bool,
) -> Result<(), SubmoduleError> {
    for link in links {
        let repository = if repository_moved {
            rebase_path(&link.repository, from, to)
        } else {
            link.repository.clone()
        };
        let root = rebase_path(&link.root, from, to);
        if root != link.root || repository != link.repository {
            if workspace_metadata_dir(&root).is_dir() {
                write_repository_pointer(&root, &repository)?;
            }
            SimpleWorkspaceStore::load(&repository.join("workspace_store"))
                .map_err(|err| SubmoduleError(err.to_string()))?
                .add(&link.name, &root)
                .map_err(|err| SubmoduleError(err.to_string()))?;
        }
    }
    Ok(())
}

fn restore_workspace_links(links: &[WorkspaceLink]) -> Result<(), SubmoduleError> {
    for link in links {
        if workspace_metadata_dir(&link.root).is_dir()
            && workspace_metadata_dir(&link.root).join("repo") != link.repository
        {
            write_repository_pointer(&link.root, &link.repository)?;
        }
        SimpleWorkspaceStore::load(&link.repository.join("workspace_store"))
            .map_err(|err| SubmoduleError(err.to_string()))?
            .add(&link.name, &link.root)
            .map_err(|err| SubmoduleError(err.to_string()))?;
    }
    Ok(())
}

/// Validates an existing child without adopting or migrating legacy metadata.
pub fn validate_working_copy(
    root: &Path,
    path: &RepoPathBuf,
    disk: &Path,
) -> Result<(), SubmoduleError> {
    let expected = repository_path(root, path)?;
    validate_repository(&expected, disk)
}

/// Opaque checkout/config input for the versioned observation cache.
pub fn observation_file_state(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid observation file",
            ));
        }
        let mut bytes = Vec::with_capacity(64);
        for value in [
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
            u64::from(metadata.mode()),
        ] {
            bytes.extend(value.to_le_bytes());
        }
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("tree_state" | "submodules.db")
        ) && let Some(revision) = crate::local_working_copy::tree_state_revision(path)?
        {
            bytes.extend(revision);
        }
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        fs::read(path)
    }
}

fn validate_repository(expected: &Path, disk: &Path) -> Result<(), SubmoduleError> {
    #[cfg(unix)]
    let same = match repository_identity_matches(expected, disk) {
        Some((same, _)) => same,
        None => repository_path_matches(expected, disk)?,
    };
    #[cfg(not(unix))]
    let same = repository_path_matches(expected, disk)?;
    if !same {
        return Err(SubmoduleError(format!(
            "Submodule {} does not use its shared repository; legacy layouts are unsupported",
            disk.display()
        )));
    }
    Ok(())
}

fn repository_path_matches(expected: &Path, disk: &Path) -> Result<bool, SubmoduleError> {
    let loader = DefaultWorkspaceLoaderFactory.create(disk)?;
    // Pointer-backed loaders have already canonicalized the repository path.
    Ok(loader.repo_path() == expected || fs::canonicalize(loader.repo_path())? == expected)
}

#[cfg(unix)]
fn repository_identity_matches(expected: &Path, disk: &Path) -> Option<(bool, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = workspace_metadata_dir(disk);
    let pointer = metadata.join("repo");
    if !pointer.is_file() {
        return None;
    }
    let bytes = fs::read(pointer).ok()?;
    let target = crate::file_util::path_from_bytes(&bytes).ok()?;
    let actual = fs::metadata(metadata.join(target)).ok()?;
    let expected = fs::metadata(expected).ok()?;
    Some((
        actual.is_dir()
            && expected.is_dir()
            && actual.dev() == expected.dev()
            && actual.ino() == expected.ino(),
        bytes,
    ))
}

/// Adopts an embedded repository without changing commits or operation history.
pub fn adopt_working_copy(
    root: &Path,
    path: &RepoPathBuf,
    disk: &Path,
) -> Result<(), SubmoduleError> {
    let target = repository_path(root, path)?;
    let loader = DefaultWorkspaceLoaderFactory
        .create(disk)
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let previous = fs::canonicalize(loader.repo_path())?;
    if previous == target {
        return Ok(());
    }
    if previous != workspace_metadata_dir(disk).join("repo")
        || !fs::symlink_metadata(&previous)?.is_dir()
    {
        return Err(SubmoduleError(
            "Submodule repository is not owned by this workspace".into(),
        ));
    }
    if target.exists() {
        return Err(SubmoduleError(format!(
            "Submodule already has permanent repository storage: {}",
            target.display()
        )));
    }
    let links = workspace_links(&previous)?;
    fs::create_dir_all(target.parent().expect("repository has parent"))?;
    fs::rename(&previous, &target)?;
    if let Err(error) = update_workspace_links(&links, &previous, &target, true)
        .and_then(|()| write_repository_pointer(disk, &target))
    {
        if workspace_metadata_dir(disk).join("repo").is_file() {
            fs::remove_file(workspace_metadata_dir(disk).join("repo"))?;
        }
        fs::rename(&target, &previous)?;
        restore_workspace_links(&links)?;
        return Err(error);
    }
    Ok(())
}

fn move_working_copy(repository: &Path, from: &Path, to: &Path) -> Result<(), SubmoduleError> {
    let links = workspace_links(repository)?;
    fs::rename(from, to)?;
    if let Err(error) = update_workspace_links(&links, from, to, false) {
        fs::rename(to, from)?;
        restore_workspace_links(&links)?;
        return Err(error);
    }
    Ok(())
}

/// Caches local files and working-copy metadata while leaving the repository in place.
pub fn unload_working_copy(root: &Path, path: &RepoPathBuf) -> Result<(), SubmoduleError> {
    let disk = child_path(root, path)?;
    if !workspace_metadata_dir(&disk).is_dir() {
        if disk.exists() && fs::read_dir(&disk)?.next().is_some() {
            return Err(SubmoduleError(format!(
                "Submodule directory is not empty: {}",
                disk.display()
            )));
        }
        fs::create_dir_all(&disk)?;
        return Ok(());
    }
    if has_cached_working_copy(root, path)? {
        return Err(SubmoduleError(format!(
            "Submodule already has a cached working copy: {path:?}"
        )));
    }
    validate_working_copy(root, path, &disk)?;
    let repository = repository_path(root, path)?;
    let cache = working_copy_cache_path(root, path)?;
    fs::create_dir_all(cache.parent().expect("cache has parent"))?;
    move_working_copy(&repository, &disk, &cache)?;
    if let Err(error) = fs::create_dir(&disk) {
        move_working_copy(&repository, &cache, &disk)?;
        return Err(error.into());
    }
    Ok(())
}

/// Restores cached files and metadata without moving permanent repository storage.
pub fn restore_working_copy(root: &Path, path: &RepoPathBuf) -> Result<bool, SubmoduleError> {
    if !has_cached_working_copy(root, path)? {
        return Ok(false);
    }
    let disk = child_path(root, path)?;
    if disk.exists() {
        if fs::read_dir(&disk)?.next().is_some() {
            return Err(SubmoduleError(format!(
                "Cannot restore cached submodule over a non-empty directory: {}",
                disk.display()
            )));
        }
        fs::remove_dir(&disk)?;
    }
    fs::create_dir_all(disk.parent().expect("child has parent"))?;
    let cache = working_copy_cache_path(root, path)?;
    validate_working_copy(root, path, &cache)?;
    let repository = repository_path(root, path)?;
    move_working_copy(&repository, &cache, &disk)?;
    Ok(true)
}

/// Placement state and the last child change observed by its owner.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct SubmoduleState {
    /// Resolved URL used to initialize this submodule.
    pub url: String,
    /// Last successfully checked out commit.
    pub checkout: Option<String>,
    /// Last gitlink accepted by a parent observation or initial load.
    pub recorded: Option<String>,
    /// Change ID last observed in the child's working copy.
    #[serde(default)]
    pub observed_change: Option<String>,
}

/// Synchronization state specific to one workspace, never shared across siblings.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SubmoduleStates {
    /// Stable identity for this owner workspace, retained across moves and renames.
    #[serde(default)]
    pub storage_id: Option<String>,
    /// Entries keyed by normalized repository path.
    #[serde(default)]
    pub modules: SubmoduleStateMap,
}

impl SubmoduleStates {
    /// Loads a module's direct synchronization records from its owner session.
    pub fn load_managed(
        scope: &jj_local_util::metadata::MetadataScope,
    ) -> Result<Self, SubmoduleError> {
        state::load_managed(scope)
    }

    /// Stages only modified synchronization records; never publishes independently.
    pub fn save_managed(
        &self,
        scope: &jj_local_util::metadata::MetadataScope,
    ) -> Result<(), SubmoduleError> {
        state::save_managed(self, scope)
    }

    /// Loads state without creating any directories.
    pub fn load(root: &Path) -> Result<Self, SubmoduleError> {
        state::load(root)
    }

    /// Atomically saves state alongside the workspace's other local metadata.
    pub fn save(&self, root: &Path) -> Result<(), SubmoduleError> {
        state::save(self, root)
    }
}

/// Replaces a file atomically without following a destination symlink.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SubmoduleError> {
    let parent = path
        .parent()
        .ok_or_else(|| SubmoduleError("Missing parent directory".into()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary
        .persist(path)
        .map_err(|err| SubmoduleError(err.to_string()))?;
    Ok(())
}

/// Resolves relative declarations against origin, a sole remote, or the workspace.
pub fn resolve_url(root: &Path, repo: &dyn Repo, source: &str) -> Result<String, SubmoduleError> {
    resolve_url_for_store(root, repo.store(), source)
}

/// Resolves nested module sources without constructing an independent KK repo.
pub fn resolve_url_for_store(
    root: &Path,
    store: &crate::store::Store,
    source: &str,
) -> Result<String, SubmoduleError> {
    let relative = source.starts_with("./") || source.starts_with("../");
    let git_repo = git::get_git_repo(store).map_err(|err| SubmoduleError(err.to_string()))?;
    let names = git::get_all_remote_names(store).map_err(|err| SubmoduleError(err.to_string()))?;
    let name = names
        .iter()
        .find(|name| name.as_str() == "origin")
        .or_else(|| (names.len() == 1).then(|| &names[0]));
    let mut url = if relative {
        if let Some(name) = name {
            let remote = git_repo
                .find_remote(name.as_str())
                .map_err(|err| SubmoduleError(err.to_string()))?;
            let base = remote
                .url(gix::remote::Direction::Fetch)
                .ok_or_else(|| SubmoduleError("Submodule parent remote has no URL".into()))?;
            resolve_relative_url(
                base.to_bstring()
                    .to_str()
                    .map_err(|err| SubmoduleError(err.to_string()))?,
                source,
            )?
        } else if names.is_empty() {
            gix::url::parse(root.join(source).to_string_lossy().as_bytes())
                .map_err(|err| SubmoduleError(err.to_string()))?
        } else {
            return Err(SubmoduleError(
                "Relative submodule URL requires origin or a single remote".into(),
            ));
        }
    } else {
        gix::url::parse(source).map_err(|err| SubmoduleError(err.to_string()))?
    };
    url.canonicalize(root)
        .map_err(|err| SubmoduleError(err.to_string()))?;
    String::from_utf8(url.to_bstring().into()).map_err(|err| SubmoduleError(err.to_string()))
}

fn resolve_relative_url(base: &str, relative: &str) -> Result<gix::Url, SubmoduleError> {
    let mut url = gix::url::parse(base).map_err(|err| SubmoduleError(err.to_string()))?;
    let path = url
        .path
        .to_str()
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let combined = format!("{}/{relative}", path.trim_end_matches('/'));
    let absolute = combined.starts_with('/');
    let mut parts = Vec::new();
    for part in combined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(SubmoduleError(
                        "Submodule URL escapes its remote path".into(),
                    ));
                }
            }
            part => parts.push(part),
        }
    }
    url.path = format!(
        "{}{joined}",
        if absolute { "/" } else { "" },
        joined = parts.join("/")
    )
    .into();
    Ok(url)
}

/// Protects a child commit referred to by parent history from child GC.
pub fn retain_commit(repo: &dyn Repo, id: &CommitId) -> Result<(), SubmoduleError> {
    let git_repo =
        git::get_git_repo(repo.store()).map_err(|err| SubmoduleError(err.to_string()))?;
    let oid = gix::ObjectId::from_hex(id.hex().as_bytes())
        .map_err(|err| SubmoduleError(err.to_string()))?;
    if oid.kind() != git_repo.object_hash() || oid.is_null() {
        return Err(SubmoduleError(
            "Submodule commit has an incompatible object format or is root()".into(),
        ));
    }
    git_repo
        .reference(
            format!("refs/jj/submodules/{}", id.hex()),
            oid,
            gix::refs::transaction::PreviousValue::Any,
            "retain submodule gitlink",
        )
        .map_err(|err| SubmoduleError(err.to_string()))?;
    Ok(())
}

/// Fetches a pinned commit not advertised by a remote branch.
pub fn fetch_commit(
    repo: &dyn Repo,
    id: &CommitId,
    options: git::GitSubprocessOptions,
    callback: &mut dyn git::GitSubprocessCallback,
) -> Result<(), SubmoduleError> {
    use crate::git_subprocess::GitFetchStatus;
    use crate::git_subprocess::GitSubprocessContext;

    let backend =
        git::get_git_backend(repo.store()).map_err(|err| SubmoduleError(err.to_string()))?;
    let context = GitSubprocessContext::from_git_backend(backend, options);
    let reference = git::RefSpec::forced(id.hex(), format!("refs/jj/submodules/{}", id.hex()));
    match context
        .spawn_fetch(
            crate::ref_name::RemoteName::new("origin"),
            &[reference],
            &[],
            callback,
            None,
        )
        .map_err(|err| SubmoduleError(err.to_string()))?
    {
        GitFetchStatus::Updates(_) => Ok(()),
        GitFetchStatus::NoRemoteRef(_) => Err(SubmoduleError(format!(
            "Submodule remote does not provide commit {}",
            id.hex()
        ))),
    }
}

/// Reports untracked (including ignored) files before a potentially destructive operation.
pub async fn check_files(root: &Path, commit: &crate::commit::Commit) -> Result<(), SubmoduleError> {
    if commit.has_conflict() {
        return Err(SubmoduleError(format!(
            "Submodule has conflicts: {}",
            root.display()
        )));
    }
    let mut tracked = HashSet::new();
    let mut gitlinks = HashSet::new();
    let mut entries = commit.tree().entries_matching(&EverythingMatcher);
    while let Some((path, value)) = entries.next().await {
        let value = value.map_err(|err| SubmoduleError(err.to_string()))?;
        let path = path.as_internal_file_string().to_owned();
        if matches!(value.as_normal(), Some(TreeValue::GitSubmodule(_))) {
            gitlinks.insert(path.clone());
        }
        tracked.insert(path);
    }
    let declared: HashSet<_> = ModulesFile::load(root)?
        .modules()?
        .into_iter()
        .map(|module| module.path.as_internal_file_string().to_owned())
        .collect();
    fn visit(
        root: &Path,
        directory: &Path,
        tracked: &HashSet<String>,
        gitlinks: &HashSet<String>,
        declared: &HashSet<String>,
    ) -> Result<(), SubmoduleError> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if directory == root && entry.file_name() == crate::workspace::METADATA_DIR {
                continue;
            }
            if directory == root
                && entry.file_name() == ".git"
                && crate::workspace::has_virtual_git(root)
            {
                continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(|err| SubmoduleError(err.to_string()))?;
            let relative = relative
                .to_str()
                .ok_or_else(|| {
                    SubmoduleError(format!(
                        "Submodule contains a non-UTF-8 path: {}",
                        path.display()
                    ))
                })?
                .replace('\\', "/");
            let kind = entry.file_type()?;
            if kind.is_dir() {
                // Only declared gitlinks are checked independently by the coordinator.
                if gitlinks.contains(&relative) && declared.contains(&relative) {
                    continue;
                }
                visit(root, &path, tracked, gitlinks, declared)?;
            } else if !tracked.contains(&relative) || gitlinks.contains(&relative) {
                return Err(SubmoduleError(format!(
                    "Submodule has untracked or ignored file: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }
    visit(root, root, &tracked, &gitlinks, &declared)
}

/// Refuses removal of a workspace whose current commit is not published.
pub async fn check_published(repo: &dyn Repo, id: &CommitId) -> Result<(), SubmoduleError> {
    let remote_heads: Vec<_> = repo
        .view()
        .all_remote_bookmarks()
        .chain(repo.view().all_remote_tags())
        .filter(|(symbol, _)| symbol.remote.as_str() != "git")
        .flat_map(|(_, reference)| reference.target.adds().flatten().cloned())
        .collect();
    if id == repo.store().root_commit_id() {
        return Ok(());
    }
    for head in &remote_heads {
        if repo
            .index()
            .is_ancestor(id, head)
            .await
            .map_err(|err| SubmoduleError(err.to_string()))?
        {
            return Ok(());
        }
    }
    Err(SubmoduleError(format!(
        "Submodule has unpublished commit {}",
        id.hex()
    )))
}

/// Gets a resolved gitlink without guessing a side of a conflict.
pub async fn gitlink(
    repo: &dyn Repo,
    workspace: &crate::ref_name::WorkspaceName,
    path: &RepoPathBuf,
) -> Result<Option<CommitId>, SubmoduleError> {
    let id = repo
        .view()
        .get_wc_commit_id(workspace)
        .ok_or_else(|| SubmoduleError("No working-copy commit".into()))?;
    let commit = repo
        .store()
        .get_commit_async(id)
        .await
        .map_err(|err| SubmoduleError(err.to_string()))?;
    let value = commit
        .tree()
        .path_value(path)
        .await
        .map_err(|err| SubmoduleError(err.to_string()))?;
    match value.as_resolved() {
        Some(Some(TreeValue::GitSubmodule(id))) if id != repo.store().root_commit_id() => {
            Ok(Some(id.clone()))
        }
        Some(Some(TreeValue::GitSubmodule(_))) => Err(SubmoduleError(
            "A submodule pin must be a non-root Git commit".into(),
        )),
        Some(None) => Ok(None),
        _ => Err(SubmoduleError(format!(
            "Submodule path is conflicted or is not a gitlink: {path:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn observation_state_detects_preserved_mtime_edits_and_replacements() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("checkout");
        fs::write(&path, "before")?;
        let modified = fs::metadata(&path)?.modified()?;
        let before = observation_file_state(&path)?;
        std::thread::sleep(std::time::Duration::from_millis(2));
        fs::write(&path, "edited")?;
        fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_times(fs::FileTimes::new().set_modified(modified))?;
        assert_ne!(observation_file_state(&path)?, before);
        let held = fs::File::open(&path)?;
        let before = observation_file_state(&path)?;
        let mut replacement = tempfile::NamedTempFile::new_in(root.path())?;
        replacement.write_all(b"edited")?;
        replacement
            .as_file()
            .set_times(fs::FileTimes::new().set_modified(modified))?;
        replacement.persist(&path).map_err(|err| err.error)?;
        assert_ne!(observation_file_state(&path)?, before);
        drop(held);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn repository_identity_follows_pointer_targets_and_rejects_other_owners()
    -> Result<(), Box<dyn std::error::Error>> {
        let temporary = tempfile::tempdir()?;
        let root = fs::canonicalize(temporary.path())?;
        let owned = root.join("owned");
        let other = root.join("outside/other");
        fs::create_dir(&owned)?;
        fs::create_dir_all(&other)?;
        fs::create_dir(root.join("outside/owned"))?;
        let child = root.join("child");
        fs::create_dir_all(child.join(".kk"))?;
        let pointer = child.join(".kk/repo");
        fs::write(&pointer, "../../owned")?;
        assert!(validate_repository(&owned, &child).is_ok());
        std::os::unix::fs::symlink(&owned, root.join("alias"))?;
        fs::write(&pointer, "../../alias")?;
        assert!(validate_repository(&owned, &child).is_ok());
        std::os::unix::fs::symlink(&other, root.join("wrong-alias"))?;
        // Lexically cancelling wrong-alias/.. would incorrectly name `owned`.
        fs::write(&pointer, "../../wrong-alias/../owned")?;
        assert!(validate_repository(&owned, &child).is_err());
        fs::remove_file(&pointer)?;
        fs::create_dir(&pointer)?;
        assert!(validate_repository(&owned, &child).is_err());
        Ok(())
    }

    #[test]
    fn modules_preserve_unrelated_config() {
        let mut file = ModulesFile::parse(b"# comment\n[other]\n key = value\n").unwrap();
        let path = validate_path("deps/a b").unwrap();
        file.add(&path, "../a.git").unwrap();
        assert_eq!(
            ModulesFile::parse(&file.to_bytes())
                .unwrap()
                .modules()
                .unwrap()[0]
                .url,
            "../a.git"
        );
        assert_eq!(file.modules().unwrap()[0].path, path);
        assert!(
            String::from_utf8(file.to_bytes())
                .unwrap()
                .contains("# comment")
        );
        file.remove("deps/a b");
        assert!(file.modules().unwrap().is_empty());
        assert!(
            String::from_utf8(file.to_bytes())
                .unwrap()
                .contains("key = value")
        );
    }

    #[test]
    fn modules_refresh_after_successful_and_failed_edits() {
        let mut file =
            ModulesFile::parse(b"[submodule \"first\"]\npath=deps/a\nurl=first\n").unwrap();
        let mut copy = file.modules().unwrap();
        copy[0].url = "changed by caller".into();
        assert_eq!(file.modules().unwrap()[0].url, "first");

        file.add(&validate_path("deps/b").unwrap(), "second")
            .unwrap();
        assert_eq!(
            file.modules()
                .unwrap()
                .iter()
                .map(|module| module.name.as_str())
                .collect::<Vec<_>>(),
            ["first", "deps/b"]
        );
        file.remove("first");
        assert_eq!(
            file.modules().unwrap()[0].path,
            validate_path("deps/b").unwrap()
        );

        assert!(
            file.add(&validate_path("deps/b/nested").unwrap(), "third")
                .is_err()
        );
        assert!(file.modules().is_err());
        file.remove("deps/b/nested");
        assert_eq!(file.modules().unwrap().len(), 1);
        file.remove("deps/b");
        assert!(file.modules().unwrap().is_empty());
    }

    #[test]
    fn discovery_retains_only_unambiguous_bindings_in_any_order() {
        let sections = [
            ("ok", "valid", "repo"),
            ("ok", "valid", "repo"),
            ("name", "a", "repo"),
            ("name", "b", "repo"),
            ("alias", "b", "other"),
            ("root", "dep", "repo"),
            ("nested", "dep/nested", "repo"),
            ("unsafe", "../outside", "repo"),
            ("empty", "ignored", ""),
        ];
        let mut sections = sections
            .map(|(name, path, url)| format!("[submodule \"{name}\"]\npath={path}\nurl={url}\n"));
        for _ in 0..2 {
            let text = sections.concat();
            assert!(ModulesFile::parse(text.as_bytes()).is_err());
            let modules = ModulesFile::discover(text.as_bytes());
            assert_eq!(
                modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
                ["ok"]
            );
            sections.reverse();
        }
        assert!(ModulesFile::discover(b"[broken").is_empty());
    }

    #[test]
    fn modules_validate_component_prefixes_in_declaration_order() {
        for (first, second) in [("a", "a/b"), ("a/b", "a"), ("a/b", "a/b")] {
            let text = format!(
                "[submodule \"first\"]\npath={first}\nurl=x\n[submodule \
                 \"second\"]\npath={second}\nurl=y\n"
            );
            let error = ModulesFile::parse(text.as_bytes()).err().unwrap();
            assert_eq!(
                error.0,
                "Duplicate, overlapping, or invalid submodule \"second\""
            );
        }
        let text =
            b"[submodule \"first\"]\npath=a/bb\nurl=x\n[submodule \"second\"]\npath=a/b\nurl=y\n";
        let file = ModulesFile::parse(text).unwrap();
        let modules = file.modules().unwrap();
        assert_eq!(modules[0].path, validate_path("a/bb").unwrap());
        assert_eq!(modules[1].path, validate_path("a/b").unwrap());
    }

    #[test]
    fn rejects_unsafe_and_overlapping_paths() {
        for path in [
            "", "/a", "../a", "a/../b", "a/", ".kk/a", ".jj/a", "a/.git", "a\\b",
        ] {
            assert!(validate_path(path).is_err(), "{path}");
        }
        assert!(
            ModulesFile::parse(
                b"[submodule \"a\"]\npath=a\nurl=x\n[submodule \"b\"]\npath=a/b\nurl=y\n"
            )
            .is_err()
        );
    }

    #[test]
    fn relative_remote_urls() {
        for (base, expected) in [
            ("https://host/org/main.git", "https://host/org/sub.git"),
            ("user@host:org/main.git", "user@host:org/sub.git"),
            ("/repos/main.git", "/repos/sub.git"),
        ] {
            assert_eq!(
                resolve_relative_url(base, "../sub.git")
                    .unwrap()
                    .to_bstring(),
                expected
            );
        }
    }

    #[test]
    fn state_is_local_to_each_workspace() {
        let temporary = tempfile::tempdir().unwrap();
        let first = temporary.path().join("first");
        let second = temporary.path().join("second");
        fs::create_dir_all(first.join(".kk/working_copy")).unwrap();
        fs::create_dir_all(second.join(".kk/working_copy")).unwrap();
        let mut state = SubmoduleStates::default();
        state.modules.insert(
            "deps/child".into(),
            SubmoduleState {
                url: "remote".into(),
                checkout: Some("old".into()),
                recorded: Some("new".into()),
                observed_change: Some("change".into()),
            },
        );
        state.save(&first).unwrap();
        assert_eq!(
            SubmoduleStates::load(&first).unwrap().modules["deps/child"]
                .recorded
                .as_deref(),
            Some("new")
        );
        assert!(SubmoduleStates::load(&second).unwrap().modules.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_child_paths() {
        let temporary = tempfile::tempdir().unwrap();
        let outside = temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, temporary.path().join("link")).unwrap();
        assert!(child_path(temporary.path(), &validate_path("link/child").unwrap()).is_err());
        assert!(!outside.join("child").exists());
    }
}
