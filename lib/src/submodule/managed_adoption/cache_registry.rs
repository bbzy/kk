// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Root-owned locations of retained auxiliary module worktrees.

use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataExport;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::registration::Registration;
use super::retirement::MetadataRetirement;

pub(super) const KIND: &str = "adopted-module-caches-v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainedCache {
    path: Vec<u8>,
    identity: Identity,
}

/// Stage locations before retirement. Files stay in the lossless archive while
/// their module/workspace keys are translated into the new owner's namespaces.
pub fn stage(
    owner: &MetadataSession,
    export: &MetadataExport,
    registration: &Registration,
    primary: Identity,
    source: &Path,
    destination: &Path,
    retirement: &MetadataRetirement,
) -> io::Result<()> {
    for record in export
        .records
        .iter()
        .filter(|record| record.module == ROOT && record.workspace == ROOT && record.kind == KIND)
    {
        if record.key.len() != 32 {
            return Err(invalid("Invalid retained cache identity"));
        }
        let module: Identity = record.key[..16].try_into().unwrap();
        let workspace: Identity = record.key[16..].try_into().unwrap();
        let module = *registration
            .namespaces
            .modules
            .get(&module)
            .ok_or_else(|| invalid("Retained cache module is not registered"))?;
        let workspace = *registration
            .namespaces
            .workspaces
            .get(&workspace)
            .ok_or_else(|| invalid("Retained cache workspace is not registered"))?;
        let old: RetainedCache = serde_json::from_slice(&record.value)?;
        let path = resolve(source, &old)?;
        save(owner, destination, module, workspace, &path, retirement)?;
    }
    for workspace in &registration.workspaces {
        if workspace.id == primary {
            continue;
        }
        let Some(root) = &workspace.path else {
            continue;
        };
        for module in &registration.modules {
            if module.source == ROOT {
                continue;
            }
            let path = root
                .join(".kk/managed-cache/unloaded")
                .join(crate::hex_util::encode_hex(&module.source));
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
                Ok(_) => {}
            }
            let target_workspace = *registration
                .namespaces
                .workspaces
                .get(&workspace.id)
                .ok_or_else(|| invalid("Auxiliary cache workspace is not mapped"))?;
            save(
                owner,
                destination,
                module.destination.id,
                target_workspace,
                &path,
                retirement,
            )?;
        }
    }
    Ok(())
}

/// Resolve one auxiliary cache without scanning other modules or workspaces.
pub fn locate(
    owner: &MetadataSession,
    repository: &Path,
    module: Identity,
    workspace: Identity,
) -> io::Result<Option<PathBuf>> {
    let key = cache_key(module, workspace)?;
    owner
        .scope(ROOT, ROOT)
        .record(KIND, &key)
        .map_err(io::Error::other)?
        .map(|bytes| resolve(repository, &serde_json::from_slice(&bytes)?))
        .transpose()
}

fn save(
    owner: &MetadataSession,
    destination: &Path,
    module: Identity,
    workspace: Identity,
    path: &Path,
    retirement: &MetadataRetirement,
) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() || fs::canonicalize(path)? != path {
        return Err(invalid(
            "Retained cache path is not a real canonical directory",
        ));
    }
    let target = retirement.relocated_path(path)?;
    let relative = target.strip_prefix(destination).map_err(io::Error::other)?;
    validate_relative(relative)?;
    let retained = RetainedCache {
        path: path_to_bytes(relative).map_err(io::Error::other)?.to_vec(),
        identity: FileIdentity::from_symlink_path(path)?.persistent_id()?,
    };
    let key = cache_key(module, workspace)?;
    let value = serde_json::to_vec(&retained)?;
    let scope = owner.scope(ROOT, ROOT);
    if scope
        .record(KIND, &key)
        .map_err(io::Error::other)?
        .is_some_and(|previous| previous != value)
    {
        return Err(invalid("Retained cache conflicts with destination"));
    }
    scope
        .set_record(KIND, &key, Some(value))
        .map_err(io::Error::other)
}

fn resolve(repository: &Path, cache: &RetainedCache) -> io::Result<PathBuf> {
    let relative = path_from_bytes(&cache.path).map_err(io::Error::other)?;
    validate_relative(relative)?;
    let path = repository.join(relative);
    if !fs::symlink_metadata(&path)?.is_dir()
        || fs::canonicalize(&path)? != path
        || FileIdentity::from_symlink_path(&path)?.persistent_id()? != cache.identity
    {
        return Err(invalid("Retained cache directory changed"));
    }
    Ok(path)
}

fn cache_key(module: Identity, workspace: Identity) -> io::Result<Vec<u8>> {
    if module == ROOT || workspace == ROOT {
        return Err(invalid("Invalid retained cache namespace"));
    }
    Ok([module.as_slice(), workspace.as_slice()].concat())
}

fn validate_relative(path: &Path) -> io::Result<()> {
    if !path.starts_with("submodules/adopted-metadata")
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid("Retained cache must be inside the owner archive"));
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
    use crate::backend::CommitId;
    use crate::local_working_copy::LocalWorkingCopy;
    use crate::op_store::OperationId;
    use crate::submodule::managed::ManagedModule;
    use crate::submodule::managed_adoption::inventory::{SourceCheckout, SourceWorkspace};
    use crate::submodule::managed_adoption::namespaces::NamespaceMap;
    use crate::submodule::managed_adoption::registration::ModuleTransfer;
    use crate::submodule::managed_adoption::workspace_locks::WorkspaceLocks;

    #[test]
    fn auxiliary_cache_locations_survive_retirement_and_repeated_adoption() -> testutils::TestResult
    {
        let directory = testutils::new_temp_dir();
        let root = directory.path().join("alias");
        let source = root.join(".kk/repo");
        let state = root.join(".kk/working_copy");
        let cache = root
            .join(".kk/managed-cache/unloaded")
            .join(crate::hex_util::encode_hex(&[7; 16]));
        for path in [&source, &state, &cache] {
            fs::create_dir_all(path)?;
        }
        fs::write(source.join("metadata.db"), b"original retained bytes")?;
        fs::write(state.join("owner"), [2; 16])?;
        fs::write(state.join("type"), LocalWorkingCopy::MANAGED_NAME)?;
        fs::write(cache.join("dirty"), b"unsaved auxiliary contents")?;
        let workspace = SourceWorkspace {
            id: [2; 16],
            name: "alias".into(),
            path: Some(root),
            checkout: Some(SourceCheckout {
                operation: OperationId::new(vec![3; 64]),
                commit: CommitId::new(vec![4; 20]),
            }),
        };
        let destination = directory.path().join("destination");
        fs::create_dir(&destination)?;
        let db_file = tempfile::NamedTempFile::new_in(&destination)?;
        let database = MetadataStore::initialize(db_file.path())?;
        let owner = database.session()?;
        owner.begin()?;
        let locks = WorkspaceLocks::acquire(&source, std::slice::from_ref(&workspace))?;
        let retirement = MetadataRetirement::prepare(&source, &destination, [9; 16], &locks)?;
        let mut registration = Registration {
            namespaces: NamespaceMap {
                modules: [([7; 16], [8; 16])].into(),
                workspaces: [([2; 16], [2; 16])].into(),
            },
            workspaces: vec![workspace],
            modules: vec![ModuleTransfer {
                source: [7; 16],
                source_store: source.join("unused"),
                destination: ManagedModule {
                    id: [8; 16],
                    parent: ROOT,
                    name: "child".into(),
                    url: "native".into(),
                    git_store: "unused".into(),
                },
            }],
        };
        let export = MetadataExport {
            generation: 1,
            objects: vec![],
            records: vec![],
        };
        stage(
            &owner,
            &export,
            &registration,
            [1; 16],
            &source,
            &destination,
            &retirement,
        )?;
        stage(
            &owner,
            &export,
            &registration,
            [1; 16],
            &source,
            &destination,
            &retirement,
        )?;
        assert!(locate(&owner, &destination, [8; 16], [2; 16]).is_err());
        retirement.apply()?;
        let retained = locate(&owner, &destination, [8; 16], [2; 16])?.unwrap();
        assert_eq!(
            fs::read(retained.join("dirty"))?,
            b"unsaved auxiliary contents"
        );
        owner.commit()?;
        let export = database.snapshot()?.export()?;
        drop(owner);

        let next = directory.path().join("next");
        fs::create_dir(&next)?;
        let next_file = tempfile::NamedTempFile::new_in(&next)?;
        let next_database = MetadataStore::initialize(next_file.path())?;
        let next_owner = next_database.session()?;
        next_owner.begin()?;
        let next_locks = WorkspaceLocks::acquire(&destination, &[])?;
        let next_retirement =
            MetadataRetirement::prepare(&destination, &next, [10; 16], &next_locks)?;
        registration.namespaces.modules = [([8; 16], [11; 16])].into();
        registration.workspaces.clear();
        registration.modules.clear();
        stage(
            &next_owner,
            &export,
            &registration,
            [1; 16],
            &destination,
            &next,
            &next_retirement,
        )?;
        next_retirement.apply()?;
        let retained = locate(&next_owner, &next, [11; 16], [2; 16])?.unwrap();
        assert_eq!(
            fs::read(retained.join("dirty"))?,
            b"unsaved auxiliary contents"
        );
        assert!(locate(&next_owner, &next, [8; 16], [2; 16])?.is_none());
        fs::rename(&retained, retained.with_extension("saved"))?;
        fs::create_dir(&retained)?;
        assert!(locate(&next_owner, &next, [11; 16], [2; 16]).is_err());
        assert!(
            resolve(
                &next,
                &RetainedCache {
                    path: b"../outside".to_vec(),
                    identity: [1; 16]
                }
            )
            .is_err()
        );
        Ok(())
    }
}
