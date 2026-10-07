// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Destination registry preparation for adopted module namespaces and aliases.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::path_to_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataExport;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::inventory;
use super::inventory::SourceWorkspace;
use super::namespaces::NamespaceMap;
use crate::managed_workspace_store::ManagedWorkspaceStore;
use crate::ref_name::WorkspaceNameBuf;
use crate::submodule::managed::ManagedModule;
use crate::submodule::managed::ManagedModules;

/// A native store remains separate while its metadata moves to the destination owner.
pub struct ModuleTransfer {
    /// Namespace in the original source archive.
    pub source: Identity,
    /// Registered destination descriptor, including its future native store path.
    pub destination: ManagedModule,
    /// Original native store path; the filesystem coordinator validates and moves it.
    pub source_store: PathBuf,
}

/// Prepared identities and original locations for the destination coordinator.
pub struct Registration {
    /// Complete active namespace translation.
    pub namespaces: NamespaceMap,
    /// Every source alias and its historical checkout.
    pub workspaces: Vec<SourceWorkspace>,
    /// Parent-first native store transfers, starting with the adopted root.
    pub modules: Vec<ModuleTransfer>,
}

/// Source workspace identity and location retained by the root owner.
#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptedWorkspace {
    /// Root module of this adoption, even for a nested working-copy tree.
    pub module: Identity,
    /// Original stable source workspace identity.
    pub source_workspace: Identity,
    /// Active destination namespace, shared with the root for the primary checkout.
    pub workspace: Identity,
    /// Original source name, distinct from any internal registry label.
    pub name: String,
    /// Original physical path in platform-native encoding; absent when forgotten.
    pub path: Option<Vec<u8>>,
    /// Durable source handoff identifying the complete original archive.
    pub handoff: Identity,
}

/// Registers all source modules and aliases in the destination preparation.
/// The root module is already registered. This creates no native stores or files;
/// the coordinator must abort the destination on failure and validate all physical
/// inputs before it publishes. Auxiliary workspace IDs intentionally have no root
/// workspace-path entry: they are module aliases, not independent root checkouts.
pub fn stage(
    export: &MetadataExport,
    source_repository: &Path,
    destination_repository: &Path,
    registry: &ManagedModules,
    module: Identity,
    primary: Identity,
    handoff: Identity,
) -> io::Result<Registration> {
    let root = registry.get(module)?;
    let workspaces = inventory::workspaces(export, source_repository)?;
    if !workspaces.iter().any(|workspace| {
        workspace.id == primary && workspace.path.is_some() && workspace.checkout.is_some()
    }) {
        return Err(invalid(
            "Adoption primary workspace has no registered checkout",
        ));
    }
    let workspace = registry.scope(ROOT).workspace_id();
    if workspace == ROOT
        || workspaces
            .iter()
            .any(|entry| entry.id == workspace && entry.id != primary)
    {
        return Err(invalid(
            "Adoption primary namespace collides with a source alias",
        ));
    }
    let global = registry.repository_scope(ROOT);
    let names = ManagedWorkspaceStore::new(destination_repository.to_owned(), global.clone());
    names.workspace_name(workspace).map_err(io::Error::other)?;
    let source_modules = modules(export)?;
    let mut by_parent = BTreeMap::<Identity, Vec<ManagedModule>>::new();
    for child in source_modules {
        by_parent.entry(child.parent).or_default().push(child);
    }
    let mut namespaces = NamespaceMap {
        modules: BTreeMap::from([(ROOT, module)]),
        workspaces: BTreeMap::from([(ROOT, ROOT)]),
    };
    for source in &workspaces {
        let target = if source.id == primary {
            workspace
        } else {
            source.id
        };
        namespaces.workspaces.insert(source.id, target);
    }
    for record in &export.records {
        if !namespaces.workspaces.contains_key(&record.workspace) {
            return Err(invalid("Source has an unregistered workspace namespace"));
        }
    }
    let mut transfers = vec![ModuleTransfer {
        source: ROOT,
        destination: root,
        source_store: source_repository.join("store"),
    }];
    let mut used = BTreeSet::from([module]);
    let mut queue = VecDeque::from([ROOT]);
    while let Some(parent) = queue.pop_front() {
        for child in by_parent.remove(&parent).unwrap_or_default() {
            let destination =
                registry.register(namespaces.modules[&parent], &child.name, &child.url)?;
            if !used.insert(destination.id) {
                return Err(invalid("Source modules alias one destination identity"));
            }
            namespaces.modules.insert(child.id, destination.id);
            queue.push_back(child.id);
            transfers.push(ModuleTransfer {
                source: child.id,
                destination,
                source_store: source_repository.join(child.git_store),
            });
        }
    }
    if !by_parent.is_empty() {
        return Err(invalid("Source module parents are missing or cyclic"));
    }
    if export
        .objects
        .iter()
        .any(|object| !namespaces.modules.contains_key(&object.module))
        || export
            .records
            .iter()
            .any(|record| !namespaces.modules.contains_key(&record.module))
    {
        return Err(invalid("Source has an unregistered module namespace"));
    }
    let inherited = export
        .records
        .iter()
        .filter(|record| {
            record.module == ROOT
                && record.workspace == ROOT
                && record.kind == "adopted-workspaces-v1"
        })
        .map(|record| decode_alias(&record.key, &record.value))
        .collect::<io::Result<Vec<_>>>()?;
    let auxiliary = inherited
        .iter()
        .map(|alias| alias.workspace)
        .collect::<BTreeSet<_>>();
    for source in &workspaces {
        if source.id != primary {
            let label: WorkspaceNameBuf = format!(
                "adopted-{}-{}",
                crate::hex_util::encode_hex(&module),
                crate::hex_util::encode_hex(&source.id)
            )
            .into();
            if names
                .ensure_workspace_id(&label, Some(source.id))
                .map_err(io::Error::other)?
                != source.id
            {
                return Err(invalid(
                    "Adopted workspace registry label conflicts with existing identity",
                ));
            }
        }
        if source.path.is_none() && source.checkout.is_none() && auxiliary.contains(&source.id) {
            continue;
        }
        let alias = AdoptedWorkspace {
            module,
            source_workspace: source.id,
            workspace: namespaces.workspaces[&source.id],
            name: source.name.as_str().to_owned(),
            path: source
                .path
                .as_ref()
                .map(|path| path_to_bytes(path).map(Vec::from))
                .transpose()
                .map_err(io::Error::other)?,
            handoff,
        };
        stage_alias(&global, &alias)?;
    }
    for mut alias in inherited {
        alias.module = *namespaces
            .modules
            .get(&alias.module)
            .ok_or_else(|| invalid("Inherited alias has an unregistered module"))?;
        alias.workspace = *namespaces
            .workspaces
            .get(&alias.workspace)
            .ok_or_else(|| invalid("Inherited alias has an unregistered workspace"))?;
        stage_alias(&global, &alias)?;
    }
    Ok(Registration {
        namespaces,
        workspaces,
        modules: transfers,
    })
}

/// Lists retained aliases without scanning unrelated module registrations.
pub fn aliases(registry: &ManagedModules, module: Identity) -> io::Result<Vec<AdoptedWorkspace>> {
    registry.get(module)?;
    registry
        .repository_scope(ROOT)
        .records("adopted-workspaces-v1", &module)
        .map_err(io::Error::other)?
        .into_iter()
        .map(|(key, bytes)| decode_alias(&key, &bytes))
        .collect()
}

fn decode_alias(key: &[u8], bytes: &[u8]) -> io::Result<AdoptedWorkspace> {
    let value: AdoptedWorkspace = serde_json::from_slice(bytes)?;
    if key.len() != 32
        || value.module == ROOT
        || value.source_workspace == ROOT
        || value.workspace == ROOT
        || value.name.is_empty()
        || key[..16] != value.module
        || key[16..] != value.source_workspace
    {
        return Err(invalid("Invalid adopted workspace registration"));
    }
    Ok(value)
}

fn stage_alias(
    scope: &jj_local_util::metadata::MetadataScope,
    alias: &AdoptedWorkspace,
) -> io::Result<()> {
    let key = [alias.module.as_slice(), alias.source_workspace.as_slice()].concat();
    let bytes = serde_json::to_vec(alias)?;
    if scope
        .record("adopted-workspaces-v1", &key)
        .map_err(io::Error::other)?
        .is_some_and(|existing| existing != bytes)
    {
        return Err(invalid(
            "Adopted workspace conflicts with existing alias state",
        ));
    }
    scope
        .set_record("adopted-workspaces-v1", &key, Some(bytes))
        .map_err(io::Error::other)
}

fn modules(export: &MetadataExport) -> io::Result<Vec<ManagedModule>> {
    let mut sources = BTreeMap::new();
    for record in export.records.iter().filter(|record| {
        record.module == ROOT && record.workspace == ROOT && record.kind == "module-sources"
    }) {
        sources.insert(record.key.clone(), record.value.clone());
    }
    for object in export
        .objects
        .iter()
        .filter(|object| object.module == ROOT && object.kind == "module-sources")
    {
        sources.insert(object.key.clone(), object.value.clone());
    }
    let mut modules = BTreeMap::new();
    for object in export
        .objects
        .iter()
        .filter(|object| object.module == ROOT && object.kind == "modules")
    {
        let module: ManagedModule = serde_json::from_slice(&object.value)?;
        let source_key = serde_json::to_vec(&(module.parent, &module.name, &module.url))?;
        if sources.get(&source_key).map(Vec::as_slice) != Some(module.id.as_slice()) {
            return Err(invalid(
                "Source module descriptor disagrees with source registry",
            ));
        }
        if object.key != module.id
            || module.id == ROOT
            || module.parent == module.id
            || module.name.is_empty()
            || module.url.is_empty()
            || module.git_store.is_empty()
            || Path::new(&module.git_store)
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || modules.insert(module.id, module).is_some()
        {
            return Err(invalid("Invalid source module descriptor"));
        }
    }
    Ok(modules.into_values().collect())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jj_local_util::metadata::MetadataStore;
    use prost::Message as _;

    use super::*;
    use crate::backend::CommitId;
    use crate::managed_op_store::ManagedOpStore;
    use crate::object_id::ObjectId as _;
    use crate::op_store::OpStore as _;
    use crate::op_store::Operation;
    use crate::op_store::RootOperationData;
    use crate::op_store::View;
    use jj_local_working_copy::protos::local_working_copy::Checkout;
    use crate::workspace_store::WorkspaceStore as _;

    fn source(repository: &Path) -> testutils::TestResult<MetadataExport> {
        source_with_ids(repository, [1; 16], [2; 16])
    }

    fn source_with_ids(
        repository: &Path,
        primary: Identity,
        alias: Identity,
    ) -> testutils::TestResult<MetadataExport> {
        pollster::block_on(async {
            let file = repository.join("metadata.db");
            std::fs::File::create(&file)?;
            let store = MetadataStore::initialize(&file)?;
            let owner = Arc::new(store.session()?);
            owner.begin()?;
            let scope = owner.scope(ROOT, ROOT);
            let names = ManagedWorkspaceStore::new(repository.to_owned(), scope.clone());
            let root_commit = CommitId::from_bytes(&[0; 20]);
            let operations = ManagedOpStore::new(
                scope.clone(),
                RootOperationData {
                    root_commit_id: root_commit.clone(),
                },
            );
            for (name, id) in [("default", primary), ("alias", alias)] {
                let name: WorkspaceNameBuf = name.into();
                names.ensure_workspace_id(&name, Some(id))?;
                names.add(&name, &repository.join(name.as_str()))?;
                let mut view = View::make_root(root_commit.clone());
                view.wc_commit_ids
                    .insert(name.clone(), CommitId::from_bytes(&[id[0]; 20]));
                let mut operation = Operation::make_root(operations.write_view(&view).await?);
                operation
                    .parents
                    .push(operations.root_operation_id().clone());
                let operation_id = operations.write_operation(&operation).await?;
                owner.scope(ROOT, id).set_record(
                    "checkout",
                    b"",
                    Some(
                        Checkout {
                            operation_id: operation_id.to_bytes(),
                            workspace_name: name.as_str().to_owned(),
                        }
                        .encode_to_vec(),
                    ),
                )?;
            }
            let registry = ManagedModules::new(repository.to_owned(), primary, owner.clone());
            let first = registry.register(ROOT, "child", "native-source")?;
            registry.register(first.id, "nested", "nested-source")?;
            owner.commit()?;
            Ok(store.snapshot()?.export()?)
        })
    }

    #[test]
    fn registers_nested_modules_and_alias_ids_without_creating_root_workspaces()
    -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let export = source(directory.path())?;
        let target = directory.path().join("destination");
        std::fs::create_dir(&target)?;
        let file = tempfile::NamedTempFile::new_in(&target)?;
        let store = MetadataStore::initialize(file.path())?;
        let owner = Arc::new(store.session()?);
        owner.begin()?;
        let names = ManagedWorkspaceStore::new(target.clone(), owner.scope(ROOT, ROOT));
        let name: WorkspaceNameBuf = "owner".into();
        names.ensure_workspace_id(&name, Some([200; 16]))?;
        let registry = ManagedModules::new(target.clone(), [200; 16], owner.clone());
        let root = registry.register(ROOT, "adopted", "source")?;
        owner.commit()?;
        for publish in [false, true] {
            owner.begin()?;
            let registered = stage(
                &export,
                directory.path(),
                &target,
                &registry,
                root.id,
                [1; 16],
                [9; 16],
            )?;
            let retried = stage(
                &export,
                directory.path(),
                &target,
                &registry,
                root.id,
                [1; 16],
                [9; 16],
            )?;
            assert_eq!(registered.namespaces.modules, retried.namespaces.modules);
            assert_eq!(registered.modules.len(), 3);
            assert_eq!(registered.namespaces.workspaces[&[1; 16]], [200; 16]);
            assert_eq!(registered.namespaces.workspaces[&[2; 16]], [2; 16]);
            assert_eq!(registered.modules[1].destination.parent, root.id);
            assert_eq!(
                registered.modules[2].destination.parent,
                registered.modules[1].destination.id
            );
            let retained = aliases(&registry, root.id)?;
            assert_eq!(retained.len(), 2);
            assert_eq!(retained[1].source_workspace, [2; 16]);
            assert_eq!(retained[1].workspace, [2; 16]);
            let label = names.workspace_name([2; 16])?;
            assert!(names.get_workspace_path(&label)?.is_none());
            assert_eq!(
                retained[1].path,
                Some(path_to_bytes(&directory.path().join("alias"))?.to_vec())
            );
            assert!(
                store
                    .snapshot()?
                    .records(ROOT, ROOT, "adopted-workspaces-v1", b"")?
                    .is_empty()
            );
            assert!(!target.join("submodules").exists());
            if publish {
                owner.commit()?;
            } else {
                owner.abort();
            }
        }
        Ok(())
    }

    #[test]
    fn repeated_adoption_preserves_nested_aliases_and_original_archive_tokens()
    -> testutils::TestResult {
        use crate::submodule::managed_adoption::SourceHandoff;
        use crate::submodule::managed_adoption::archived_export;
        use crate::submodule::managed_adoption::namespaces;

        let directory = testutils::new_temp_dir();
        let a = directory.path().join("a");
        let b = directory.path().join("b");
        let c = directory.path().join("c");
        for path in [&a, &b, &c] {
            std::fs::create_dir(path)?;
        }
        let expected_a = source(&a)?;
        source_with_ids(&b, [200; 16], [201; 16])?;
        source_with_ids(&c, [210; 16], [211; 16])?;
        let b_store = MetadataStore::load(&b.join("metadata.db"), true)?;
        let b_owner = Arc::new(b_store.session()?);
        let b_registry = ManagedModules::new(b.clone(), [200; 16], b_owner.clone());
        let b_lock = b_owner.lock_filesystem()?;
        b_owner.begin()?;
        let adopted_a = b_registry.register(ROOT, "adopted-a", "source-a")?;
        let a_gate = SourceHandoff::prepare(&a, &b, adopted_a.id)?;
        let a_token = a_gate.token();
        a_gate.stage_archive(&b_owner)?;
        let a_registration = stage(
            a_gate.export(),
            &a,
            &b,
            &b_registry,
            adopted_a.id,
            [1; 16],
            a_token,
        )?;
        namespaces::stage(
            &b_owner,
            a_gate.export(),
            &a_registration.namespaces,
            a_token,
        )?;
        b_owner.commit()?;
        drop(b_lock);
        drop(a_gate);
        let expected_b = b_store.snapshot()?.export()?;
        let c_store = MetadataStore::load(&c.join("metadata.db"), true)?;
        let c_owner = Arc::new(c_store.session()?);
        let c_registry = ManagedModules::new(c.clone(), [210; 16], c_owner.clone());
        let _c_lock = c_owner.lock_filesystem()?;
        c_owner.begin()?;
        let adopted_b = c_registry.register(ROOT, "adopted-b", "source-b")?;
        let b_gate = SourceHandoff::prepare(&b, &c, adopted_b.id)?;
        let b_token = b_gate.token();
        b_gate.stage_archive(&c_owner)?;
        let b_registration = stage(
            b_gate.export(),
            &b,
            &c,
            &c_registry,
            adopted_b.id,
            [200; 16],
            b_token,
        )?;
        namespaces::stage(
            &c_owner,
            b_gate.export(),
            &b_registration.namespaces,
            b_token,
        )?;
        let nested_a = b_registration.namespaces.modules[&adopted_a.id];
        let inherited = aliases(&c_registry, nested_a)?;
        assert_eq!(inherited.len(), 2);
        assert_eq!(inherited[0].source_workspace, [1; 16]);
        assert_eq!(inherited[0].workspace, [210; 16]);
        assert_eq!(inherited[1].source_workspace, [2; 16]);
        assert_eq!(inherited[1].workspace, [2; 16]);
        assert_eq!(inherited[1].name, "alias");
        assert_eq!(
            inherited[1].path,
            Some(path_to_bytes(&a.join("alias"))?.to_vec())
        );
        assert_eq!(inherited[1].handoff, a_token);
        assert_eq!(aliases(&c_registry, adopted_b.id)?.len(), 2);
        assert_eq!(
            archived_export(&c_owner, a_token)?.as_ref(),
            Some(&expected_a)
        );
        assert_eq!(
            archived_export(&c_owner, b_token)?.as_ref(),
            Some(&expected_b)
        );
        c_owner.commit()?;
        assert_eq!(
            archived_export(&c_store.session()?, a_token)?.as_ref(),
            Some(&expected_a)
        );
        let names = ManagedWorkspaceStore::new(c.clone(), c_owner.scope(ROOT, ROOT));
        let label = names.workspace_name([2; 16])?;
        assert!(names.get_workspace_path(&label)?.is_none());
        Ok(())
    }

    #[test]
    fn registration_rejects_alias_collision_and_invalid_source_descriptor() -> testutils::TestResult
    {
        let directory = testutils::new_temp_dir();
        let export = source(directory.path())?;
        let file = tempfile::NamedTempFile::new_in(directory.path())?;
        let store = MetadataStore::initialize(file.path())?;
        let owner = Arc::new(store.session()?);
        owner.begin()?;
        let names =
            ManagedWorkspaceStore::new(directory.path().to_owned(), owner.scope(ROOT, ROOT));
        let name: WorkspaceNameBuf = "owner".into();
        names.ensure_workspace_id(&name, Some([200; 16]))?;
        let existing: WorkspaceNameBuf = "existing".into();
        names.ensure_workspace_id(&existing, Some([2; 16]))?;
        let registry = ManagedModules::new(directory.path().to_owned(), [200; 16], owner.clone());
        let root = registry.register(ROOT, "adopted", "source")?;
        owner.commit()?;
        let before = store.snapshot()?.export()?;
        owner.begin()?;
        assert!(
            stage(
                &export,
                directory.path(),
                directory.path(),
                &registry,
                root.id,
                [1; 16],
                [9; 16]
            )
            .is_err()
        );
        owner.abort();
        assert_eq!(store.snapshot()?.export()?, before);
        let mut broken = export.clone();
        let module = broken
            .objects
            .iter_mut()
            .find(|object| object.kind == "modules")
            .unwrap();
        let mut descriptor: ManagedModule = serde_json::from_slice(&module.value)?;
        descriptor.parent = descriptor.id;
        module.value = serde_json::to_vec(&descriptor)?;
        owner.begin()?;
        let error = stage(
            &broken,
            directory.path(),
            directory.path(),
            &registry,
            root.id,
            [1; 16],
            [9; 16],
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("Source module descriptor"));
        owner.abort();
        assert_eq!(store.snapshot()?.export()?, before);
        Ok(())
    }
}
