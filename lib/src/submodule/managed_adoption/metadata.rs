// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Prepare adopted metadata against the still-unmoved native Git stores.

use std::io;
use std::sync::Arc;

use jj_local_util::file_util::path_from_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::ROOT;

use super::SourceHandoff;
use super::namespaces;
use super::registration;
use super::registration::Registration;
use crate::git_backend::GitBackend;
use crate::migration::owner_history;
use crate::settings::UserSettings;
use crate::store::Store;
use crate::submodule::managed::ManagedModules;
use crate::submodule::managed_working_copy::ManagedModuleWorkingCopy;

/// Stages the archive, active namespaces, historical native roots and checkouts.
/// The caller holds the destination maintenance lock and must abort its session
/// on failure. This does not move stores, update worktree files or publish either
/// owner. Physical workspace locks and the durable transfer journal remain the
/// coordinator's responsibility before source retirement.
pub async fn stage(
    settings: &UserSettings,
    owner: &Arc<MetadataSession>,
    source: &SourceHandoff,
    workspace: Identity,
    primary: Identity,
) -> io::Result<Registration> {
    source.stage_archive(owner)?;
    let source_repository =
        path_from_bytes(&source.intent.source.path).map_err(io::Error::other)?;
    let destination = path_from_bytes(&source.intent.destination.path).map_err(io::Error::other)?;
    let registry = ManagedModules::new(destination.to_owned(), workspace, owner.clone());
    let registration = registration::stage(
        source.export(),
        source_repository,
        destination,
        &registry,
        source.intent.module,
        primary,
        source.token(),
    )?;
    namespaces::stage(
        owner,
        source.export(),
        &registration.namespaces,
        source.token(),
    )?;

    for transfer in &registration.modules {
        let module = transfer.destination.id;
        let scope = owner.scope(module, ROOT);
        let backend = GitBackend::load_managed(
            &crate::default_backend_factories::git_backend_settings(&settings).map_err(io::Error::other)?,
            &transfer.source_store,
            scope.clone(),
        )
        .map_err(io::Error::other)?;
        let history = owner_history::inspect_managed(&scope).map_err(io::Error::other)?;
        let required = owner_history::required_roots(&scope, &history.operation_heads)
            .map_err(io::Error::other)?;
        backend
            .retain_legacy_history_roots(&history.commit_roots, &required)
            .map_err(io::Error::other)?;
        let store = Store::new(
            Box::new(backend),
            crate::signing_factory::signer_from_settings(settings).map_err(io::Error::other)?,
            settings.merge_options().map_err(io::Error::other)?,
        );
        for original in &registration.workspaces {
            let scope = owner.scope(module, registration.namespaces.workspaces[&original.id]);
            let checkout = if transfer.source == ROOT {
                original
                    .checkout
                    .as_ref()
                    .map(|checkout| (checkout.commit.clone(), original.path.is_some()))
            } else {
                ManagedModuleWorkingCopy::checkout_state(&scope).map_err(io::Error::other)?
            };
            if let Some((pin, loaded)) = checkout {
                ManagedModuleWorkingCopy::stage_managed(&store, &scope, &pin, None, loaded)
                    .await
                    .map_err(io::Error::other)?;
            }
        }
    }
    Ok(registration)
}

#[cfg(test)]
mod tests {
    use pollster::FutureExt as _;

    use super::*;
    use crate::default_backend_factories::default_backend_factories;
    use crate::managed_workspace_store::ManagedWorkspaceStore;
    use crate::metadata::MetadataStore;
    use crate::object_id::ObjectId as _;
    use crate::ref_name::WorkspaceName;
    use crate::workspace::Workspace;

    #[test]
    fn stages_real_native_history_without_moving_or_snapshotting_files() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let mut config = crate::config::StackedConfig::with_defaults();
        config.add_layer(crate::config::ConfigLayer::parse(
            crate::config::ConfigSource::User,
            "user.name='Test User'\nuser.email='test@example.invalid'\n",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        let factories = default_backend_factories();
        let source_root = directory.path().join("source");
        let destination_root = directory.path().join("destination");
        for root in [&source_root, &destination_root] {
            std::fs::create_dir(root)?;
            Workspace::init_owned_internal_git(
                &settings,
                root,
                WorkspaceName::DEFAULT,
                gix::hash::Kind::Sha1,
                &factories,
            )
            .block_on()?;
        }
        std::fs::write(source_root.join("dirty"), "unsnapshotted contents")?;
        let source_repository = source_root.join(".kk/repo");
        let destination = destination_root.join(".kk/repo");
        let source_database = MetadataStore::load(&source_repository.join("metadata.db"), true)?;
        let source_owner = Arc::new(source_database.session()?);
        let source_names =
            ManagedWorkspaceStore::new(source_repository.clone(), source_owner.scope(ROOT, ROOT));
        let source_workspace = source_names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
        let source_registry = ManagedModules::new(
            source_repository.clone(),
            source_workspace,
            source_owner.clone(),
        );
        source_owner.begin()?;
        let mut nested = Vec::new();
        for loaded in [true, false] {
            let name = if loaded { "loaded" } else { "cached" };
            let module = source_registry.register(ROOT, name, "nested-source")?;
            let store =
                source_registry.initialize_store(module.id, &settings, gix::hash::Kind::Sha1)?;
            let root = store.get_commit(store.root_commit_id())?;
            let mut data = root.store_commit().as_ref().clone();
            data.parents = vec![root.id().clone()];
            data.change_id = crate::backend::ChangeId::new(vec![7; store.change_id_length()]);
            let commit = store.write_commit(data, None).block_on()?;
            let disk = source_root.join(name);
            let cache = source_root.join(".kk/managed-cache").join(name);
            std::fs::create_dir_all(&disk)?;
            std::fs::create_dir_all(&cache)?;
            let scope = source_registry.scope(module.id);
            ManagedModuleWorkingCopy::initialize(
                store.clone(),
                disk.clone(),
                cache,
                &crate::local_working_copy::TreeStateSettings::try_from_user_settings(&settings)?,
                scope.clone(),
                commit.id(),
            )
            .block_on()?;
            ManagedModuleWorkingCopy::set_loaded(&scope, loaded)?;
            let mut checkout: serde_json::Value =
                serde_json::from_slice(&scope.record("module-checkout", b"")?.unwrap())?;
            checkout["future-field"] = serde_json::json!("retained");
            scope.set_record("module-checkout", b"", Some(serde_json::to_vec(&checkout)?))?;
            std::fs::write(disk.join("dirty"), "nested dirty contents")?;
            nested.push((module.id, commit.id().clone(), loaded, disk));
        }
        source_owner.commit()?;
        let database = MetadataStore::load(&destination.join("metadata.db"), true)?;
        let before = database.snapshot()?.export()?;
        let owner = Arc::new(database.session()?);
        let _lock = owner.lock_filesystem()?;
        let names = ManagedWorkspaceStore::new(destination.clone(), owner.scope(ROOT, ROOT));
        let workspace = names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
        let registry = ManagedModules::new(destination.clone(), workspace, owner.clone());
        owner.begin()?;
        let module = registry.register(ROOT, "adopted", "source")?;
        let handoff = SourceHandoff::prepare(&source_repository, &destination, module.id)?;
        let sources = super::super::inventory::workspaces(handoff.export(), &source_repository)?;
        let primary = sources.iter().find(|source| source.path.is_some()).unwrap();
        let pin = &primary.checkout.as_ref().unwrap().commit;
        for _ in 0..2 {
            let result = stage(&settings, &owner, &handoff, workspace, primary.id).block_on()?;
            assert_eq!(result.modules.len(), 3);
            for (original, pin, loaded, disk) in &nested {
                let target = registry.scope(result.namespaces.modules[original]);
                assert_eq!(
                    ManagedModuleWorkingCopy::checkout_state(&target)?,
                    Some((pin.clone(), *loaded))
                );
                let checkout: serde_json::Value =
                    serde_json::from_slice(&target.record("module-checkout", b"")?.unwrap())?;
                assert_eq!(checkout["future-field"], "retained");
                assert_eq!(
                    std::fs::read_to_string(disk.join("dirty"))?,
                    "nested dirty contents"
                );
            }
            assert_eq!(
                ManagedModuleWorkingCopy::checkout_state(&registry.scope(module.id))?,
                Some((pin.clone(), true))
            );
            assert!(
                registry
                    .repository_scope(module.id)
                    .record("legacy-history-roots-v1", pin.as_bytes())?
                    .is_some()
            );
            assert!(!registry.git_store_path(module.id)?.exists());
            assert!(source_repository.join("store/git").exists());
            assert!(source_repository.join("metadata.db").exists());
            assert_eq!(
                std::fs::read_to_string(source_root.join("dirty"))?,
                "unsnapshotted contents"
            );
            assert_eq!(database.snapshot()?.export()?, before);
        }
        owner.abort();
        assert_eq!(database.snapshot()?.export()?, before);
        Ok(())
    }
}
