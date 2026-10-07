// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Small owner locators for adopted aliases outside the owner's directory tree.

use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataStore;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::registration::AdoptedWorkspace;
use crate::managed_workspace_store::ManagedWorkspaceStore;
use crate::workspace_store::WorkspaceStore as _;

const MARKER: &str = "managed-module";

/// A locator, never an independent operation store or working-copy database.
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleAlias {
    version: u32,
    repository: Vec<u8>,
    owner_workspace: Identity,
    module: Identity,
    workspace: Identity,
    source_workspace: Identity,
    handoff: Identity,
}

impl ModuleAlias {
    /// Builds the locator from the owner's prepared alias registration.
    pub fn prepare(
        repository: &Path,
        owner_workspace: Identity,
        alias: &AdoptedWorkspace,
    ) -> io::Result<Self> {
        let locator = Self {
            version: 1,
            repository: path_to_bytes(repository)
                .map_err(io::Error::other)?
                .to_vec(),
            owner_workspace,
            module: alias.module,
            workspace: alias.workspace,
            source_workspace: alias.source_workspace,
            handoff: alias.handoff,
        };
        locator.validate()?;
        Ok(locator)
    }

    /// Installs after the coordinator journals the new bytes and expected prior
    /// marker. Caller holds both adoption owners' locks; unexpected files are
    /// preserved. Staging lives in the owner repo, not in the alias worktree.
    pub fn install(&self, root: &Path, previous: Option<&[u8]>) -> io::Result<()> {
        self.validate()?;
        if fs::canonicalize(root)? != root {
            return Err(invalid("Module alias path is not canonical"));
        }
        let metadata = root.join(".kk");
        match fs::create_dir(&metadata) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        check_directory(&metadata)?;
        let path = metadata.join(MARKER);
        let desired = serde_json::to_vec(self)?;
        let existing = match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() => Some(fs::read(&path)?),
            Ok(_) => return Err(invalid("Module alias marker is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if existing.as_deref() != Some(desired.as_slice()) {
            if existing.as_deref() != previous {
                return Err(invalid("Module alias marker changed"));
            }
            let repository = path_from_bytes(&self.repository).map_err(io::Error::other)?;
            let mut temporary = tempfile::NamedTempFile::new_in(repository)?;
            temporary.write_all(&desired)?;
            temporary.as_file().sync_all()?;
            if existing.is_none() {
                temporary
                    .persist_noclobber(&path)
                    .map_err(|error| error.error)?;
            } else {
                temporary.persist(&path).map_err(|error| error.error)?;
            }
        }
        #[cfg(unix)]
        {
            fs::File::open(&metadata)?.sync_all()?;
            fs::File::open(root)?.sync_all()?;
        }
        Ok(())
    }

    /// Reads only this marker. Ordinary root workspaces have no module locator.
    pub fn read(root: &Path) -> io::Result<Option<Self>> {
        Ok(Self::read_with_bytes(root)?.map(|(locator, _)| locator))
    }

    pub(super) fn read_with_bytes(root: &Path) -> io::Result<Option<(Self, Vec<u8>)>> {
        let metadata = root.join(".kk");
        let path = metadata.join(MARKER);
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() => {}
            Ok(_) => return Err(invalid("Module alias marker is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        check_directory(&metadata)?;
        let bytes = fs::read(path)?;
        let locator: Self = serde_json::from_slice(&bytes)?;
        locator.validate()?;
        Ok(Some((locator, bytes)))
    }

    pub(super) fn matches_registration(&self, repository: &Path, alias: &AdoptedWorkspace) -> bool {
        path_from_bytes(&self.repository).ok() == Some(repository)
            && self.module == alias.module
            && self.workspace == alias.workspace
            && self.source_workspace == alias.source_workspace
            && self.handoff == alias.handoff
    }

    pub(super) fn owner_workspace_id(&self) -> Identity {
        self.owner_workspace
    }

    /// Resolves a published alias to the owning root workspace. Pending adoption
    /// is recovered through the root first; it is never treated as an independent
    /// child repository when the alias registration is not published yet.
    pub fn owner_root(&self, alias_root: &Path) -> io::Result<PathBuf> {
        self.validate()?;
        let repository = path_from_bytes(&self.repository).map_err(io::Error::other)?;
        let database = MetadataStore::load(&repository.join("metadata.db"), false)
            .map_err(io::Error::other)?;
        if database
            .pending_preparation()
            .map_err(io::Error::other)?
            .is_some()
        {
            return Err(invalid(
                "Adoption is pending; recover it from the owner workspace",
            ));
        }
        let owner = database.session().map_err(io::Error::other)?;
        let scope = owner.scope(ROOT, ROOT);
        let mut key = self.module.to_vec();
        key.extend(self.source_workspace);
        let bytes = scope
            .record("adopted-workspaces-v1", &key)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("Module alias is not registered with this owner"))?;
        let alias: AdoptedWorkspace = serde_json::from_slice(&bytes)?;
        if alias.module != self.module
            || alias.workspace != self.workspace
            || alias.source_workspace != self.source_workspace
            || alias.handoff != self.handoff
            || alias.path.as_deref()
                != Some(path_to_bytes(&fs::canonicalize(alias_root)?).map_err(io::Error::other)?)
        {
            return Err(invalid(
                "Module alias locator disagrees with owner registration",
            ));
        }
        let names = ManagedWorkspaceStore::new(repository.to_owned(), scope);
        let name = names
            .workspace_name(self.owner_workspace)
            .map_err(io::Error::other)?;
        let root = names
            .get_workspace_path(&name)
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("Owning root workspace has no physical path"))?;
        validate_owner_root(&root, repository, self.owner_workspace)?;
        Ok(root)
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != 1
            || [
                self.owner_workspace,
                self.module,
                self.workspace,
                self.source_workspace,
                self.handoff,
            ]
            .contains(&ROOT)
            || !path_from_bytes(&self.repository)
                .map_err(io::Error::other)?
                .is_absolute()
        {
            return Err(invalid("Invalid module alias locator"));
        }
        Ok(())
    }
}

pub(super) fn validate_owner_root(
    root: &Path,
    repository: &Path,
    workspace: Identity,
) -> io::Result<()> {
    let metadata = root.join(".kk");
    let state = metadata.join("working_copy");
    for path in [&metadata, &state] {
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(invalid("Owning workspace metadata was replaced"));
        }
    }
    let pointer = metadata.join("repo");
    let kind = fs::symlink_metadata(&pointer)?.file_type();
    let target = if kind.is_dir() {
        pointer
    } else if kind.is_file() {
        metadata.join(path_from_bytes(&fs::read(pointer)?).map_err(io::Error::other)?)
    } else {
        return Err(invalid("Owning workspace repository locator was replaced"));
    };
    if fs::canonicalize(target)? != fs::canonicalize(repository)? {
        return Err(invalid("Owning workspace points to another repository"));
    }
    for name in ["owner", "type"] {
        if !fs::symlink_metadata(state.join(name))?.is_file() {
            return Err(invalid("Owning workspace locator is not a regular file"));
        }
    }
    if fs::read(state.join("owner"))? != workspace
        || fs::read_to_string(state.join("type"))?.trim()
            != crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME
    {
        return Err(invalid("Owning workspace identity or type changed"));
    }
    Ok(())
}

fn check_directory(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(invalid("Module alias metadata is not a real directory"));
    }
    for entry in fs::read_dir(path)? {
        if entry?.file_name() != MARKER {
            return Err(invalid("Module alias metadata contains unexpected files"));
        }
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ref_name::WorkspaceName;

    #[test]
    fn alias_redirects_only_matching_published_registration_and_preserves_conflicts()
    -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = directory.path().join("owner");
        let repository = root.join(".kk/repo");
        let alias_root = directory.path().join("external-alias");
        fs::create_dir_all(&repository)?;
        let state = root.join(".kk/working_copy");
        fs::create_dir(&state)?;
        fs::write(state.join("owner"), [1; 16])?;
        fs::write(
            state.join("type"),
            crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME,
        )?;
        fs::create_dir(&alias_root)?;
        fs::write(alias_root.join("dirty"), "keep")?;
        fs::File::create(repository.join("metadata.db"))?;
        let database = MetadataStore::initialize(&repository.join("metadata.db"))?;
        let owner = database.session()?;
        owner.begin()?;
        let scope = owner.scope(ROOT, ROOT);
        let names = ManagedWorkspaceStore::new(repository.clone(), scope.clone());
        names.ensure_workspace_id(WorkspaceName::DEFAULT, Some([1; 16]))?;
        names.add(WorkspaceName::DEFAULT, &root)?;
        let alias = AdoptedWorkspace {
            module: [2; 16],
            source_workspace: [3; 16],
            workspace: [4; 16],
            name: "original-alias".into(),
            path: Some(path_to_bytes(&alias_root)?.to_vec()),
            handoff: [5; 16],
        };
        let mut key = alias.module.to_vec();
        key.extend(alias.source_workspace);
        let locator = ModuleAlias::prepare(&repository, [1; 16], &alias)?;
        locator.install(&alias_root, None)?;
        assert!(locator.owner_root(&alias_root).is_err());
        scope.set_record(
            "adopted-workspaces-v1",
            &key,
            Some(serde_json::to_vec(&alias)?),
        )?;
        owner.commit()?;
        assert_eq!(ModuleAlias::read(&alias_root)?.unwrap(), locator);
        assert_eq!(locator.owner_root(&alias_root)?, root);
        let linked = directory.path().join("linked-owner");
        let linked_state = linked.join(".kk/working_copy");
        fs::create_dir_all(&linked_state)?;
        fs::write(linked.join(".kk/repo"), path_to_bytes(&repository)?)?;
        fs::write(linked_state.join("owner"), [1; 16])?;
        fs::write(
            linked_state.join("type"),
            crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME,
        )?;
        owner.begin()?;
        names.add(WorkspaceName::DEFAULT, &linked)?;
        owner.commit()?;
        assert_eq!(locator.owner_root(&alias_root)?, linked);
        let unrelated = directory.path().join("unrelated-repo");
        fs::create_dir(&unrelated)?;
        fs::write(linked.join(".kk/repo"), path_to_bytes(&unrelated)?)?;
        assert!(locator.owner_root(&alias_root).is_err());
        fs::write(linked.join(".kk/repo"), path_to_bytes(&repository)?)?;
        fs::write(linked_state.join("owner"), [9; 16])?;
        assert!(locator.owner_root(&alias_root).is_err());
        fs::write(linked_state.join("owner"), [1; 16])?;
        assert_eq!(locator.owner_root(&alias_root)?, linked);
        locator.install(&alias_root, None)?;
        assert_eq!(fs::read_to_string(alias_root.join("dirty"))?, "keep");
        let marker = alias_root.join(".kk").join(MARKER);
        fs::write(&marker, b"unexpected")?;
        assert!(locator.install(&alias_root, None).is_err());
        assert_eq!(fs::read(&marker)?, b"unexpected");
        locator.install(&alias_root, Some(b"unexpected"))?;
        fs::write(alias_root.join(".kk/repo"), b"foreign")?;
        assert!(locator.install(&alias_root, None).is_err());
        assert!(ModuleAlias::read(&alias_root).is_err());
        fs::remove_file(alias_root.join(".kk/repo"))?;
        owner.begin()?;
        owner.prepare_filesystem(b"pending root change")?;
        assert!(locator.owner_root(&alias_root).is_err());
        Ok(())
    }
}
