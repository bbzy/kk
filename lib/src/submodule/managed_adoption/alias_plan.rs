// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Durable installation plans for new and inherited module aliases.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataExport;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::alias::ModuleAlias;
use super::registration;
use super::registration::AdoptedWorkspace;
use super::registration::Registration;
use crate::submodule::managed::ManagedModules;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasInstall {
    root: Vec<u8>,
    identity: Identity,
    locator: ModuleAlias,
    previous: Option<Vec<u8>>,
}

/// Serialized with the owner's preparation before retiring source metadata.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AliasPlan {
    installs: Vec<AliasInstall>,
}

impl AliasPlan {
    /// Root aliases lose their old .kk during retirement; inherited aliases keep
    /// their existing tiny marker, whose exact bytes are captured for replacement.
    /// Primary module roots need no marker: normal ancestor discovery finds their
    /// owner, and managed module directories must not contain a nested .kk.
    pub fn prepare(
        source_repository: &Path,
        destination: &Path,
        workspace: Identity,
        export: &MetadataExport,
        registration: &Registration,
        registry: &ManagedModules,
    ) -> io::Result<Self> {
        let mut inherited = BTreeMap::new();
        for record in &export.records {
            if record.module == ROOT
                && record.workspace == ROOT
                && record.kind == "adopted-workspaces-v1"
            {
                let alias: AdoptedWorkspace = serde_json::from_slice(&record.value)?;
                if inherited
                    .insert((alias.module, alias.source_workspace), alias)
                    .is_some()
                {
                    return Err(invalid("Duplicate inherited alias registration"));
                }
            }
        }
        let original_workspaces: BTreeMap<_, _> = registration
            .workspaces
            .iter()
            .map(|entry| (entry.id, entry))
            .collect();
        let mut paths = BTreeSet::new();
        let mut installs = Vec::new();
        for transfer in &registration.modules {
            for alias in registration::aliases(registry, transfer.destination.id)? {
                if alias.workspace == workspace {
                    continue;
                }
                let Some(root_bytes) = &alias.path else {
                    continue;
                };
                let root = path_from_bytes(root_bytes).map_err(io::Error::other)?;
                if fs::canonicalize(root)? != root || !paths.insert(root.to_owned()) {
                    return Err(invalid(
                        "Alias path is noncanonical or shared by multiple locators",
                    ));
                }
                let previous = if transfer.source == ROOT {
                    let original = original_workspaces
                        .get(&alias.source_workspace)
                        .ok_or_else(|| invalid("Alias has no original root workspace"))?;
                    if original.path.as_deref() != Some(root) || original.checkout.is_none() {
                        return Err(invalid("Root alias does not match source inventory"));
                    }
                    None
                } else {
                    let original = inherited
                        .get(&(transfer.source, alias.source_workspace))
                        .ok_or_else(|| invalid("Inherited alias has no original registration"))?;
                    let Some((locator, bytes)) = ModuleAlias::read_with_bytes(root)? else {
                        // A former primary module has no locator. If another
                        // source workspace is primary in this adoption, its
                        // existing physical owner becomes an alias instead.
                        // Keep discovery through that ancestor, not a nested .kk.
                        let physical_owner = original_workspaces
                            .get(&original.workspace)
                            .and_then(|entry| entry.path.as_deref());
                        let (boundary, physical_owner) = if let Some(owner) = physical_owner {
                            (ROOT, owner)
                        } else {
                            // Earlier adoption may already have turned this
                            // physical owner into an external module alias.
                            // Its validated marker is the discovery boundary.
                            let mut ancestors = Vec::new();
                            for candidate in inherited.values() {
                                if candidate.workspace != original.workspace {
                                    continue;
                                }
                                let Some(bytes) = &candidate.path else {
                                    continue;
                                };
                                let path = path_from_bytes(bytes).map_err(io::Error::other)?;
                                if path == root || !root.starts_with(path) {
                                    continue;
                                }
                                let Some(locator) = ModuleAlias::read(path)? else {
                                    continue;
                                };
                                if !locator.matches_registration(source_repository, candidate)
                                    || !original_workspaces
                                        .contains_key(&locator.owner_workspace_id())
                                {
                                    return Err(invalid("Inherited ancestor locator changed"));
                                }
                                ancestors.push((candidate.module, path));
                            }
                            ancestors
                                .into_iter()
                                .max_by_key(|(_, path)| path.components().count())
                                .ok_or_else(|| invalid("Inherited alias locator is missing"))?
                        };
                        if inherited_primary_path(
                            export,
                            registration,
                            original,
                            boundary,
                            physical_owner,
                        )? != root
                        {
                            return Err(invalid("Inherited primary module path changed"));
                        }
                        for name in [".kk", ".jj", ".git"] {
                            match fs::symlink_metadata(root.join(name)) {
                                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                                Err(error) => return Err(error),
                                Ok(_) => {
                                    return Err(invalid("Inherited primary has nested metadata"));
                                }
                            }
                        }
                        continue;
                    };
                    if !locator.matches_registration(source_repository, original)
                        || original.path.as_deref() != Some(root_bytes.as_slice())
                        || !original_workspaces.contains_key(&locator.owner_workspace_id())
                    {
                        return Err(invalid(
                            "Inherited alias locator disagrees with frozen source",
                        ));
                    }
                    Some(bytes)
                };
                installs.push(AliasInstall {
                    root: root_bytes.clone(),
                    identity: FileIdentity::from_symlink_path(root)?.persistent_id()?,
                    locator: ModuleAlias::prepare(destination, workspace, &alias)?,
                    previous,
                });
            }
        }
        Ok(Self { installs })
    }

    /// Called only after source .kk retirement and durable owner checkpoint.
    /// Each marker is an expected-old-or-final update, so partial installs retry.
    pub fn apply(&self) -> io::Result<()> {
        let mut roots = BTreeSet::new();
        for install in &self.installs {
            let root = path_from_bytes(&install.root).map_err(io::Error::other)?;
            if !roots.insert(root)
                || !fs::symlink_metadata(root)?.is_dir()
                || FileIdentity::from_symlink_path(root)?.persistent_id()? != install.identity
            {
                return Err(invalid("Module alias worktree was replaced"));
            }
        }
        for install in &self.installs {
            install.locator.install(
                path_from_bytes(&install.root).map_err(io::Error::other)?,
                install.previous.as_deref(),
            )?;
        }
        Ok(())
    }
}

fn inherited_primary_path(
    export: &MetadataExport,
    registration: &Registration,
    alias: &AdoptedWorkspace,
    boundary: Identity,
    root: &Path,
) -> io::Result<std::path::PathBuf> {
    let mut module = alias.module;
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    while module != boundary {
        if !seen.insert(module) {
            return Err(invalid("Cyclic inherited module placement"));
        }
        let transfer = registration
            .modules
            .iter()
            .find(|entry| entry.source == module)
            .ok_or_else(|| invalid("Inherited module is not registered"))?;
        let parent = registration
            .modules
            .iter()
            .find(|entry| entry.destination.id == transfer.destination.parent)
            .ok_or_else(|| invalid("Inherited module parent is not registered"))?
            .source;
        let path = export
            .records
            .iter()
            .find(|record| {
                record.module == parent
                    && record.workspace == alias.workspace
                    && record.kind == "module-paths"
                    && record.key == module
            })
            .ok_or_else(|| invalid("Inherited primary placement is missing"))?;
        let path = std::str::from_utf8(&path.value).map_err(io::Error::other)?;
        paths.push(crate::submodule::validate_path(path).map_err(io::Error::other)?);
        let checkout = export
            .records
            .iter()
            .find(|record| {
                record.module == module
                    && record.workspace == alias.workspace
                    && record.kind == "module-checkout"
                    && record.key.is_empty()
            })
            .ok_or_else(|| invalid("Inherited primary checkout is missing"))?;
        let checkout: serde_json::Value = serde_json::from_slice(&checkout.value)?;
        if checkout.get("loaded").and_then(serde_json::Value::as_bool) != Some(true) {
            return Err(invalid("Inherited primary module is not loaded"));
        }
        module = parent;
    }
    let mut path = root.to_owned();
    for component in paths.into_iter().rev() {
        path = crate::submodule::child_path(&path, &component).map_err(io::Error::other)?;
    }
    Ok(path)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jj_local_util::file_util::path_to_bytes;
    use jj_local_util::metadata::ExportedRecord;
    use jj_local_util::metadata::MetadataStore;

    use super::*;
    use crate::backend::CommitId;
    use crate::op_store::OperationId;
    use crate::submodule::managed_adoption::inventory::SourceCheckout;
    use crate::submodule::managed_adoption::inventory::SourceWorkspace;
    use crate::submodule::managed_adoption::namespaces::NamespaceMap;
    use crate::submodule::managed_adoption::registration::ModuleTransfer;

    #[test]
    fn inherited_primary_routes_through_former_owner_when_primary_changes() -> testutils::TestResult
    {
        let directory = testutils::new_temp_dir();
        let b1 = directory.path().join("b1");
        let b2 = directory.path().join("b2");
        let a = b1.join("a");
        let destination = directory.path().join("c/.kk/repo");
        for path in [&a, &b2, &destination] {
            fs::create_dir_all(path)?;
        }
        fs::write(a.join("dirty"), b"uncommitted A")?;
        let database_file = tempfile::NamedTempFile::new_in(&destination)?;
        let database = MetadataStore::initialize(database_file.path())?;
        let owner = Arc::new(database.session()?);
        owner.begin()?;
        let workspace = [9; 16];
        let registry = ManagedModules::new(destination.clone(), workspace, owner.clone());
        let b_module = registry.register(ROOT, "b", "b-source")?;
        let a_module = registry.register(b_module.id, "a", "a-source")?;
        let original = AdoptedWorkspace {
            module: [3; 16],
            source_workspace: [4; 16],
            workspace: [1; 16],
            name: "original-a".into(),
            path: Some(path_to_bytes(&a)?.to_vec()),
            handoff: [5; 16],
        };
        let mut translated: AdoptedWorkspace =
            serde_json::from_slice(&serde_json::to_vec(&original)?)?;
        translated.module = a_module.id;
        let root_alias = AdoptedWorkspace {
            module: b_module.id,
            source_workspace: [1; 16],
            workspace: [1; 16],
            name: "b1".into(),
            path: Some(path_to_bytes(&b1)?.to_vec()),
            handoff: [6; 16],
        };
        for alias in [&root_alias, &translated] {
            owner.scope(ROOT, ROOT).set_record(
                "adopted-workspaces-v1",
                &[alias.module.as_slice(), alias.source_workspace.as_slice()].concat(),
                Some(serde_json::to_vec(alias)?),
            )?;
        }
        let mut export = MetadataExport {
            generation: 1,
            objects: vec![],
            records: vec![
                ExportedRecord {
                    module: ROOT,
                    workspace: ROOT,
                    kind: "adopted-workspaces-v1".into(),
                    key: [
                        original.module.as_slice(),
                        original.source_workspace.as_slice(),
                    ]
                    .concat(),
                    value: serde_json::to_vec(&original)?,
                },
                ExportedRecord {
                    module: ROOT,
                    workspace: [1; 16],
                    kind: "module-paths".into(),
                    key: original.module.to_vec(),
                    value: b"a".to_vec(),
                },
                ExportedRecord {
                    module: original.module,
                    workspace: [1; 16],
                    kind: "module-checkout".into(),
                    key: vec![],
                    value: br#"{"loaded":true}"#.to_vec(),
                },
            ],
        };
        let registration = Registration {
            namespaces: NamespaceMap {
                modules: [(ROOT, b_module.id), (original.module, a_module.id)].into(),
                workspaces: [(ROOT, ROOT), ([1; 16], [1; 16]), ([2; 16], workspace)].into(),
            },
            workspaces: [([1; 16], &b1), ([2; 16], &b2)]
                .into_iter()
                .map(|(id, root)| SourceWorkspace {
                    id,
                    name: format!("b{}", id[0]).into(),
                    path: Some(root.clone()),
                    checkout: Some(SourceCheckout {
                        operation: OperationId::new(vec![7; 64]),
                        commit: CommitId::new(vec![8; 20]),
                    }),
                })
                .collect(),
            modules: vec![
                ModuleTransfer {
                    source: ROOT,
                    destination: b_module,
                    source_store: b2.join("store"),
                },
                ModuleTransfer {
                    source: original.module,
                    destination: a_module,
                    source_store: b2.join("nested-store"),
                },
            ],
        };
        let prepare = |export: &MetadataExport| {
            AliasPlan::prepare(
                &b2,
                &destination,
                workspace,
                export,
                &registration,
                &registry,
            )
        };
        let plan = prepare(&export)?;
        assert_eq!(plan.installs.len(), 1);
        let plan: AliasPlan = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
        plan.apply()?;
        plan.apply()?;
        assert!(ModuleAlias::read(&b1)?.is_some());
        assert!(!a.join(".kk").exists());
        assert_eq!(fs::read(a.join("dirty"))?, b"uncommitted A");

        // Missing markers are not accepted merely because a path is below b1:
        // the frozen placement and loaded state must identify the exact tree.
        export.records[1].value = b"other".to_vec();
        assert!(prepare(&export).is_err());
        export.records[1].value = b"a".to_vec();
        export.records[2].value = br#"{"loaded":false}"#.to_vec();
        assert!(prepare(&export).is_err());
        export.records[2].value = br#"{"loaded":true}"#.to_vec();
        fs::create_dir(a.join(".git"))?;
        assert!(prepare(&export).is_err());
        fs::remove_dir(a.join(".git"))?;

        // On the next adoption b1 is no longer a physical root workspace in
        // C's inventory. Its inherited locator must anchor discovery for b1/a.
        let d = directory.path().join("d");
        fs::create_dir(&d)?;
        let c_module = registry.register(ROOT, "c", "c-source")?;
        let next_b = registry.register(c_module.id, "b", "b-source")?;
        let next_a = registry.register(next_b.id, "a", "a-source")?;
        export.records.clear();
        for (old, target) in [(&root_alias, next_b.id), (&translated, next_a.id)] {
            export.records.push(ExportedRecord {
                module: ROOT,
                workspace: ROOT,
                kind: "adopted-workspaces-v1".into(),
                key: [old.module.as_slice(), old.source_workspace.as_slice()].concat(),
                value: serde_json::to_vec(old)?,
            });
            let mut next: AdoptedWorkspace = serde_json::from_slice(&serde_json::to_vec(old)?)?;
            next.module = target;
            owner.scope(ROOT, ROOT).set_record(
                "adopted-workspaces-v1",
                &[target.as_slice(), next.source_workspace.as_slice()].concat(),
                Some(serde_json::to_vec(&next)?),
            )?;
        }
        export.records.extend([
            ExportedRecord {
                module: root_alias.module,
                workspace: [1; 16],
                kind: "module-paths".into(),
                key: translated.module.to_vec(),
                value: b"a".to_vec(),
            },
            ExportedRecord {
                module: translated.module,
                workspace: [1; 16],
                kind: "module-checkout".into(),
                key: vec![],
                value: br#"{"loaded":true}"#.to_vec(),
            },
        ]);
        let next_registration = Registration {
            namespaces: NamespaceMap {
                modules: BTreeMap::new(),
                workspaces: BTreeMap::new(),
            },
            workspaces: vec![
                SourceWorkspace {
                    id: [1; 16],
                    name: "alias-b1".into(),
                    path: None,
                    checkout: None,
                },
                SourceWorkspace {
                    id: workspace,
                    name: "c".into(),
                    path: Some(destination.clone()),
                    checkout: None,
                },
            ],
            modules: vec![
                ModuleTransfer {
                    source: ROOT,
                    destination: c_module,
                    source_store: destination.join("store"),
                },
                ModuleTransfer {
                    source: root_alias.module,
                    destination: next_b,
                    source_store: destination.join("b-store"),
                },
                ModuleTransfer {
                    source: translated.module,
                    destination: next_a,
                    source_store: destination.join("a-store"),
                },
            ],
        };
        let next = AliasPlan::prepare(
            &destination,
            &d,
            [10; 16],
            &export,
            &next_registration,
            &registry,
        )?;
        assert_eq!(next.installs.len(), 1);
        next.apply()?;
        next.apply()?;
        assert_eq!(
            ModuleAlias::read(&b1)?.unwrap().owner_workspace_id(),
            [10; 16]
        );
        assert!(!a.join(".kk").exists());
        assert_eq!(fs::read(a.join("dirty"))?, b"uncommitted A");
        Ok(())
    }
}
