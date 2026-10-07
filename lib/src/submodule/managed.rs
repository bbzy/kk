// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Owner-managed module identities and workspace placements.
//!
//! Modules have Git object stores, but no independently published KK repository.
//! Placement paths are relative to the immediate parent module; moving a parent
//! does not rewrite identities or placements of all its descendants.

use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataScope;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::managed_working_copy::ManagedModuleError;
use crate::repo_path::RepoPath;
use crate::repo_path::RepoPathBuf;
use crate::settings::UserSettings;
use crate::store::Store;

/// Permanent module identity; source and parent identities do not contain Git OIDs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagedModule {
    /// Stable repository-local identity shared by owner workspaces.
    pub id: Identity,
    /// Declaring module, or `ROOT` for the owning repository.
    pub parent: Identity,
    /// Declaration name, independent of its placement path.
    pub name: String,
    /// Source URL after normal relative-URL resolution.
    pub url: String,
    /// Internal Git store location relative to the owner repository directory.
    pub git_store: String,
}

/// Module registry within one owner session and one owner workspace.
pub struct ManagedModules {
    repository: PathBuf,
    workspace: Identity,
    owner: Arc<MetadataSession>,
    lfs_cache: OnceLock<jj_core::lfs_cache::LfsCache>,
}

impl ManagedModules {
    /// Workspace-relative directory for an unloaded module's retained files.
    pub fn unloaded_path(id: Identity) -> PathBuf {
        PathBuf::from(".kk/managed-cache/unloaded").join(crate::hex_util::encode_hex(&id))
    }

    /// Attaches to existing ownership; filesystem creation is explicit elsewhere.
    pub fn new(repository: PathBuf, workspace: Identity, owner: Arc<MetadataSession>) -> Self {
        Self {
            repository,
            workspace,
            owner,
            lfs_cache: OnceLock::new(),
        }
    }

    /// Gets scoped state for a module in this workspace, without publication rights.
    pub fn scope(&self, module: Identity) -> MetadataScope {
        self.owner.scope(module, self.workspace)
    }

    /// Resolves a workspace directory, including children of cached ancestors.
    /// A cached module starts a new physical path at its stable cache ID.
    pub fn working_directory(&self, root: &Path, mut id: Identity) -> io::Result<PathBuf> {
        let mut ancestors = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while id != ROOT {
            if !seen.insert(id) {
                return Err(io::Error::other("Cyclic module placement"));
            }
            let module = self.get(id)?;
            let path = self
                .scope(module.parent)
                .record("module-paths", &id)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("Module has no workspace placement"))?;
            let path = String::from_utf8(path).map_err(io::Error::other)?;
            let path = super::validate_path(&path).map_err(io::Error::other)?;
            let scope = self.scope(id);
            let checkout = super::managed_working_copy::ManagedModuleWorkingCopy::checkout(&scope)
                .map_err(io::Error::other)?;
            let cached = matches!(checkout, super::managed_state::CheckoutState::Cached(_));
            ancestors.push((id, path, cached));
            id = module.parent;
        }
        let mut directory = root.to_owned();
        for (id, path, cached) in ancestors.into_iter().rev() {
            if cached {
                directory = root.to_owned();
                let cache = Self::unloaded_path(id);
                for part in cache.components() {
                    directory.push(part);
                    match directory.symlink_metadata() {
                        Ok(metadata) if !metadata.is_dir() => {
                            return Err(io::Error::other("Module cache path is not a directory"));
                        }
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err),
                    }
                }
            } else {
                directory = super::child_path(&directory, &path).map_err(io::Error::other)?;
            }
        }
        Ok(directory)
    }

    /// Reads small observation inputs for this workspace through its owner.
    pub fn project_records(
        &self,
        modules: &[Identity],
        points: &[(&str, &[u8])],
        collections: &[&str],
    ) -> io::Result<jj_local_util::metadata::MetadataProjections> {
        self.owner
            .project_records(modules, self.workspace, points, collections)
            .map_err(io::Error::other)
    }

    /// Repository-wide module metadata shared by all owner workspaces.
    pub fn repository_scope(&self, module: Identity) -> MetadataScope {
        self.owner.scope(module, ROOT)
    }

    /// Finds a permanent identity by declaration and resolved source, never by path.
    pub fn find(
        &self,
        parent: Identity,
        name: &str,
        url: &str,
    ) -> io::Result<Option<ManagedModule>> {
        let key = serde_json::to_vec(&(parent, name, url)).map_err(io::Error::other)?;
        let global = self.owner.scope(ROOT, ROOT);
        let bytes = global
            .object("module-sources", &key)
            .map_err(io::Error::other)?;
        let bytes = match bytes {
            Some(bytes) => Some(bytes),
            None => global
                .record("module-sources", &key)
                .map_err(io::Error::other)?,
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let id = identity(&bytes)?;
        let module = self.get(id)?;
        if module.parent != parent || module.name != name || module.url != url {
            return Err(invalid("Module source identity mismatch"));
        }
        Ok(Some(module))
    }

    /// Stages a registration in the owner's transaction, without creating a KK repo.
    pub fn register(&self, parent: Identity, name: &str, url: &str) -> io::Result<ManagedModule> {
        self.register_store(parent, name, url, None)
    }

    /// Imports a native store already located inside the owner repository.
    /// Only its KK metadata is centralized; Git objects need not be moved.
    pub(crate) fn register_legacy(
        &self,
        parent: Identity,
        name: &str,
        url: &str,
        store: &str,
    ) -> io::Result<ManagedModule> {
        validate_store_path(store)?;
        self.register_store(parent, name, url, Some(store))
    }

    fn register_store(
        &self,
        parent: Identity,
        name: &str,
        url: &str,
        store: Option<&str>,
    ) -> io::Result<ManagedModule> {
        if name.is_empty() || url.is_empty() {
            return Err(invalid(
                "Module declaration name and source must be nonempty",
            ));
        }
        if let Some(module) = self.find(parent, name, url)? {
            if store.is_some_and(|path| path != module.git_store) {
                return Err(invalid("Imported module store conflicts with registry"));
            }
            return Ok(module);
        }
        if parent != ROOT {
            self.get(parent)?;
        }
        let global = self.owner.scope(ROOT, ROOT);
        let key = serde_json::to_vec(&(parent, name, url)).map_err(io::Error::other)?;
        let digest =
            crate::content_hash::blake2b_hash(&("owner-module-v1".to_owned(), key.clone()));
        let id: Identity = digest[..16].try_into().unwrap();
        if id == ROOT {
            return Err(invalid(
                "Module source collides with the reserved root identity",
            ));
        }
        let module = ManagedModule {
            id,
            parent,
            name: name.to_owned(),
            url: url.to_owned(),
            git_store: store.map(str::to_owned).unwrap_or_else(|| {
                format!(
                    "submodules/objects/{}/store",
                    crate::hex_util::encode_hex(&id)
                )
            }),
        };
        global
            .insert_object(
                "modules",
                &id,
                serde_json::to_vec(&module).map_err(io::Error::other)?,
            )
            .map_err(io::Error::other)?;
        global
            .insert_object("module-sources", &key, id.to_vec())
            .map_err(io::Error::other)?;
        Ok(module)
    }

    /// Loads a validated permanent module descriptor.
    pub fn get(&self, id: Identity) -> io::Result<ManagedModule> {
        let bytes = self
            .owner
            .scope(ROOT, ROOT)
            .object("modules", &id)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Unknown managed module"))?;
        let module: ManagedModule = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if module.id != id
            || id == ROOT
            || module.parent == id
            || module.name.is_empty()
            || module.url.is_empty()
        {
            return Err(invalid("Invalid managed module identity"));
        }
        validate_store_path(&module.git_store)?;
        Ok(module)
    }

    /// Resolves an internal Git store, rejecting absolute paths and symlink escapes.
    pub fn git_store_path(&self, id: Identity) -> io::Result<PathBuf> {
        let module = self.get(id)?;
        let mut path = self.repository.clone();
        for component in Path::new(&module.git_store).components() {
            path.push(component.as_os_str());
            super::validate_directory(&path).map_err(io::Error::other)?;
        }
        Ok(path)
    }

    /// Opens only the module's native Git objects, sharing root-owned metadata.
    pub fn load_store(
        &self,
        id: Identity,
        settings: &UserSettings,
    ) -> Result<Arc<Store>, ManagedModuleError> {
        let mut backend = crate::git_backend::GitBackend::load_managed(
            &crate::default_backend_factories::git_backend_settings(&settings)?,
            &self.git_store_path(id)?,
            self.owner.scope(id, ROOT),
        )?;
        let database = self
            .owner
            .scope(ROOT, ROOT)
            .database_path()
            .map_err(io::Error::other)?;
        let cache = self.lfs_cache.get_or_init(|| {
            jj_core::lfs_cache::LfsCache::new_shared(
                self.repository.clone(),
                database,
                "owner-pool",
            )
        });
        backend.use_owner_lfs_cache(cache)?;
        Ok(Store::new_with_progress(
            Box::new(backend),
            crate::signing_factory::signer_from_settings(settings)?,
            settings.merge_options()?,
            settings.progress().clone(),
        ))
    }

    /// Initializes native storage atomically, reusing a concurrent initializer.
    /// No child operation, workspace, or index store is created.
    pub fn initialize_store(
        &self,
        id: Identity,
        settings: &UserSettings,
        hash: gix::hash::Kind,
    ) -> Result<Arc<Store>, ManagedModuleError> {
        let git_settings = crate::default_backend_factories::git_backend_settings(&settings)?;
        let signer = crate::signing_factory::signer_from_settings(settings)?;
        let merge_options = settings.merge_options()?;
        let options = crate::git::GitSubprocessOptions::from_settings(settings)?;
        let url = self.get(id)?.url;
        let path = self.git_store_path(id)?;
        let directory = path.parent().unwrap();
        std::fs::create_dir_all(directory)?;
        let _initialization =
            jj_local_util::lock::FileLock::lock(directory.join("initialize.lock"))
                .map_err(io::Error::other)?;
        if path.exists() {
            return self.load_store(id, settings);
        }
        let temporary = tempfile::Builder::new()
            .prefix("initializing-")
            .tempdir_in(directory)?;
        let backend = crate::git_backend::GitBackend::init_managed(
            &git_settings,
            temporary.path(),
            hash,
            self.owner.scope(id, ROOT),
        )?;
        let store = Store::new_with_progress(
            Box::new(backend),
            signer,
            merge_options,
            settings.progress().clone(),
        );
        let remote = super::managed_remote::ManagedModuleRemote::new(
            store,
            self.repository_scope(id),
            options,
        );
        remote.configure_origin(&url).map_err(io::Error::other)?;
        drop(remote);
        super::managed_filesystem::rename_without_replace(temporary.path(), &path)?;
        let _retained_path = temporary.keep();
        #[cfg(unix)]
        std::fs::File::open(directory)?.sync_all()?;
        self.load_store(id, settings)
    }

    /// Stages a placement. The command layer checks local-work protection first.
    pub fn place(&self, parent: Identity, path: &RepoPath, module: Identity) -> io::Result<()> {
        if path.is_root() || self.get(module)?.parent != parent {
            return Err(invalid("Invalid module placement"));
        }
        let scope = self.scope(parent);
        let bytes = path.as_internal_file_string().as_bytes();
        if scope
            .record("module-paths", &module)
            .map_err(io::Error::other)?
            .is_some_and(|previous| previous != bytes)
            || scope
                .record("placements", bytes)
                .map_err(io::Error::other)?
                .is_some_and(|previous| previous != module)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Module already has a different placement",
            ));
        }
        scope
            .set_record("module-paths", &module, Some(bytes.to_vec()))
            .map_err(io::Error::other)?;
        self.scope(parent)
            .set_record(
                "placements",
                path.as_internal_file_string().as_bytes(),
                Some(module.to_vec()),
            )
            .map_err(io::Error::other)
    }

    /// Removes only this workspace's placement; Git objects and history stay retained.
    pub fn remove_placement(&self, parent: Identity, path: &RepoPath) -> io::Result<()> {
        let scope = self.scope(parent);
        if let Some(module) = scope
            .record("placements", path.as_internal_file_string().as_bytes())
            .map_err(io::Error::other)?
        {
            let module = identity(&module)?;
            if scope
                .record("module-paths", &module)
                .map_err(io::Error::other)?
                .as_deref()
                != Some(path.as_internal_file_string().as_bytes())
            {
                return Err(invalid("Module placement reverse lookup mismatch"));
            }
            scope
                .set_record("module-paths", &module, None)
                .map_err(io::Error::other)?;
        }
        self.scope(parent)
            .set_record(
                "placements",
                path.as_internal_file_string().as_bytes(),
                None,
            )
            .map_err(io::Error::other)
    }

    /// Lists placements under one parent, without expanding every descendant.
    pub fn placements(&self, parent: Identity) -> io::Result<Vec<(RepoPathBuf, Identity)>> {
        let reverse = self
            .scope(parent)
            .records("module-paths", b"")
            .map_err(io::Error::other)?
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        let placements = self
            .scope(parent)
            .records("placements", b"")
            .map_err(io::Error::other)?;
        if reverse.len() != placements.len() {
            return Err(invalid("Module placement reverse lookup mismatch"));
        }
        placements
            .into_iter()
            .map(|(key, value)| {
                let path = String::from_utf8(key).map_err(io::Error::other)?;
                let path = RepoPathBuf::from_internal_string(path).map_err(io::Error::other)?;
                if path.is_root() {
                    return Err(invalid("Root cannot be a module placement"));
                }
                let module = identity(&value)?;
                if self.get(module)?.parent != parent
                    || reverse.get(module.as_slice()).map(Vec::as_slice)
                        != Some(path.as_internal_file_string().as_bytes())
                {
                    return Err(invalid("Module placement parent mismatch"));
                }
                Ok((path, module))
            })
            .collect()
    }
}

fn identity(bytes: &[u8]) -> io::Result<Identity> {
    bytes
        .try_into()
        .map_err(|_| invalid("Invalid managed module ID"))
}

fn validate_store_path(path: &str) -> io::Result<()> {
    if path.is_empty()
        || Path::new(path)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid("Managed Git store must be relative to the owner"));
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use jj_local_util::metadata::MetadataStore;

    use super::*;

    #[test]
    fn concurrent_registrations_share_identity_and_atomic_native_storage() -> testutils::TestResult
    {
        let directory = tempfile::tempdir()?;
        std::fs::File::create(directory.path().join("metadata.db"))?;
        let metadata = MetadataStore::initialize(&directory.path().join("metadata.db"))?;
        let mut first_owner = metadata.session()?;
        first_owner.enable_scoped_concurrency()?;
        first_owner.begin()?;
        let first_owner = Arc::new(first_owner);
        let mut second_owner = metadata.session()?;
        second_owner.enable_scoped_concurrency()?;
        second_owner.begin()?;
        let second_owner = Arc::new(second_owner);
        let first = ManagedModules::new(directory.path().to_owned(), [1; 16], first_owner.clone());
        let second =
            ManagedModules::new(directory.path().to_owned(), [2; 16], second_owner.clone());
        let a = first.register(ROOT, "child", "https://example.invalid/source")?;
        let b = second.register(ROOT, "child", "https://example.invalid/source")?;
        assert_eq!(a, b);
        let mut config = crate::config::StackedConfig::with_defaults();
        config.add_layer(crate::config::ConfigLayer::parse(
            crate::config::ConfigSource::User,
            "user.name='Test User'\nuser.email='test@example.invalid'\n",
        )?);
        let settings = crate::settings::UserSettings::from_config_and_home_dir(config, None)?;
        let first_store = first.initialize_store(a.id, &settings, gix::hash::Kind::Sha1)?;
        let second_store = second.initialize_store(b.id, &settings, gix::hash::Kind::Sha1)?;
        assert_eq!(
            crate::git::get_git_backend(&first_store)?.git_repo_path(),
            crate::git::get_git_backend(&second_store)?.git_repo_path()
        );
        assert_eq!(first_owner.commit()?, 1);
        assert_eq!(second_owner.commit()?, 1);
        assert_eq!(
            std::fs::read_dir(directory.path().join("submodules/objects"))?.count(),
            1
        );
        Ok(())
    }

    #[test]
    fn parent_move_keeps_nested_identity_and_workspace_state() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(directory.path())?;
        let store = MetadataStore::initialize(file.path())?;
        let owner = Arc::new(store.session()?);
        let first = ManagedModules::new(directory.path().to_owned(), [1; 16], owner.clone());
        let second = ManagedModules::new(directory.path().to_owned(), [2; 16], owner.clone());
        owner.begin()?;
        let parent = first.register(ROOT, "parent", "https://example.invalid/parent")?;
        let nested = first.register(parent.id, "nested", "https://example.invalid/nested")?;
        let other_workspace = second.register(ROOT, "parent", "https://example.invalid/parent")?;
        assert_eq!(other_workspace.id, parent.id);
        first.place(ROOT, RepoPath::from_internal_string("old")?, parent.id)?;
        first.place(
            parent.id,
            RepoPath::from_internal_string("nested")?,
            nested.id,
        )?;
        second.place(ROOT, RepoPath::from_internal_string("other")?, parent.id)?;
        owner.commit()?;
        let nested_revision = first.scope(parent.id).record_revision("placements")?;
        owner.begin()?;
        first.remove_placement(ROOT, RepoPath::from_internal_string("old")?)?;
        first.place(ROOT, RepoPath::from_internal_string("renamed")?, parent.id)?;
        owner.commit()?;
        assert_eq!(first.get(nested.id)?, nested);
        assert_eq!(
            first.scope(parent.id).record_revision("placements")?,
            nested_revision
        );
        assert_eq!(
            first.placements(parent.id)?,
            vec![(RepoPathBuf::from_internal_string("nested")?, nested.id)]
        );
        assert_eq!(
            second.placements(ROOT)?,
            vec![(RepoPathBuf::from_internal_string("other")?, parent.id)]
        );
        assert!(!first.git_store_path(parent.id)?.exists());
        assert!(first.scope(ROOT).record("placements", b"old")?.is_none());
        Ok(())
    }

    #[test]
    fn aborted_registration_never_creates_a_child_repository() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(directory.path())?;
        let store = MetadataStore::initialize(file.path())?;
        let owner = Arc::new(store.session()?);
        let modules = ManagedModules::new(directory.path().to_owned(), [1; 16], owner.clone());
        owner.begin()?;
        let module = modules.register(ROOT, "name", "url")?;
        owner.abort();
        assert!(modules.find(ROOT, "name", "url")?.is_none());
        assert!(modules.get(module.id).is_err());
        assert!(!directory.path().join("submodules").exists());
        assert!(validate_store_path("../outside").is_err());
        assert!(validate_store_path("/outside").is_err());
        Ok(())
    }

    #[test]
    fn one_workspace_cannot_alias_one_module_to_multiple_directories() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let file = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(file.path())?;
        let owner = Arc::new(metadata.session()?);
        let registry = ManagedModules::new(directory.path().to_owned(), [1; 16], owner.clone());
        owner.begin()?;
        let first = registry.register(ROOT, "first", "url")?;
        let second = registry.register(ROOT, "second", "url")?;
        let path = RepoPath::from_internal_string("path")?;
        registry.place(ROOT, path, first.id)?;
        assert!(
            registry
                .place(ROOT, RepoPath::from_internal_string("alias")?, first.id)
                .is_err()
        );
        assert!(registry.place(ROOT, path, second.id).is_err());
        assert_eq!(
            registry.placements(ROOT)?,
            vec![(path.to_owned(), first.id)]
        );
        owner.commit()?;
        owner.begin()?;
        registry.remove_placement(ROOT, path)?;
        registry.place(ROOT, RepoPath::from_internal_string("moved")?, first.id)?;
        owner.commit()?;
        assert_eq!(
            registry.placements(ROOT)?,
            vec![(
                RepoPath::from_internal_string("moved")?.to_owned(),
                first.id
            )]
        );
        Ok(())
    }
}
