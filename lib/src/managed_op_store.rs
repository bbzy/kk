// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Owner-managed operation objects, prepared alongside all other metadata.

use std::collections::HashSet;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use jj_core::content_hash::blake2b_hash;
use jj_core::object_id::HexPrefix;
use jj_core::object_id::ObjectId as _;
use jj_core::object_id::PrefixResolution;
use jj_core::op_store::OpStore;
use jj_core::op_store::OpStoreError;
use jj_core::op_store::OpStoreResult;
use jj_core::op_store::Operation;
use jj_core::op_store::OperationId;
use jj_core::op_store::RootOperationData;
use jj_core::op_store::View;
use jj_core::op_store::ViewId;
use jj_local_util::metadata::MetadataError;
use jj_local_util::metadata::MetadataScope;
use prost::Message as _;

use crate::op_heads_store::OpHeadsStore;
use crate::op_heads_store::OpHeadsStoreError;
use crate::op_heads_store::OpHeadsStoreLock;
use jj_simple_stores::protos::simple_op_store as proto;
use crate::simple_op_store::operation_from_proto;
use crate::simple_op_store::operation_to_proto;
use crate::simple_op_store::view_from_proto;
use crate::simple_op_store::view_to_proto;

/// Operation objects in the owner's database, without independent publication.
#[derive(Debug)]
pub struct ManagedOpStore {
    scope: MetadataScope,
    root_data: RootOperationData,
    root_operation_id: OperationId,
    root_view_id: ViewId,
}

/// Operation-head publication staged in the owner's metadata transaction.
#[derive(Debug)]
pub struct ManagedOpHeadsStore {
    scope: MetadataScope,
    root_operation_id: OperationId,
}

struct OwnerPublicationLock;

impl OpHeadsStoreLock for OwnerPublicationLock {}

impl ManagedOpHeadsStore {
    /// The storage-type marker for owner-managed operation heads.
    pub const NAME: &str = "owner_op_heads_v1";

    /// Attaches to the same session as the operation objects.
    pub fn new(scope: MetadataScope) -> Self {
        Self {
            scope,
            root_operation_id: OperationId::from_bytes(&[0; 64]),
        }
    }
}

#[async_trait]
impl OpHeadsStore for ManagedOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        let write_error = |source| OpHeadsStoreError::Write {
            new_op_id: new_id.clone(),
            source: Box::new(source),
        };
        // Provisional heads must only refer to operation objects in this batch.
        if new_id != &self.root_operation_id
            && self
                .scope
                .object("operation", new_id.as_bytes())
                .map_err(write_error)?
                .is_none()
        {
            return Err(OpHeadsStoreError::Write {
                new_op_id: new_id.clone(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Operation head has no metadata object",
                )
                .into(),
            });
        }
        self.scope
            .set_record("op-heads", new_id.as_bytes(), Some(Vec::new()))
            .map_err(write_error)?;
        for old_id in old_ids.iter().filter(|id| *id != new_id) {
            self.scope
                .set_record("op-heads", old_id.as_bytes(), None)
                .map_err(write_error)?;
        }
        Ok(())
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let keys = self
            .scope
            .record_keys("op-heads", b"")
            .map_err(|err| OpHeadsStoreError::Read(Box::new(err)))?;
        if keys.is_empty() {
            return Ok(vec![self.root_operation_id.clone()]);
        }
        keys.into_iter()
            .map(|key| {
                if key.len() != 64 {
                    return Err(OpHeadsStoreError::Read(
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "Invalid operation head ID",
                        )
                        .into(),
                    ));
                }
                Ok(OperationId::new(key))
            })
            .collect()
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        // The owning database commit validates the generation under SQLite's
        // writer lock. No separate per-store lock is needed for correctness.
        Ok(Box::new(OwnerPublicationLock))
    }
}

impl ManagedOpStore {
    /// The storage-type marker; older executables must not open this store.
    pub const NAME: &str = "owner_op_store_v1";

    /// Attaches to an existing owner session without creating files or committing.
    pub fn new(scope: MetadataScope, root_data: RootOperationData) -> Self {
        Self {
            scope,
            root_data,
            root_operation_id: OperationId::from_bytes(&[0; 64]),
            root_view_id: ViewId::from_bytes(&[0; 64]),
        }
    }

    fn read(&self, kind: &str, id: &impl jj_core::object_id::ObjectId) -> OpStoreResult<Vec<u8>> {
        self.scope
            .object(kind, id.as_bytes())
            .map_err(|error| read_error(id, error))?
            .ok_or_else(|| OpStoreError::ObjectNotFound {
                object_type: id.object_type(),
                hash: id.hex(),
                source: None,
            })
    }

    fn write(
        &self,
        kind: &str,
        key: &[u8],
        value: Vec<u8>,
        matches_existing: impl FnOnce(&[u8]) -> bool,
    ) -> OpStoreResult<()> {
        match self.scope.insert_object(kind, key, value) {
            Ok(()) => {}
            Err(MetadataError::ObjectCollision) => {
                // IDs hash domain objects, not protobuf bytes. Migration keeps
                // old encodings intact, so reuse equivalent objects without
                // replacing their original bytes or weakening other stores.
                let existing = self.scope.object(kind, key).map_err(other)?;
                if !existing.as_deref().is_some_and(matches_existing) {
                    return Err(other(MetadataError::ObjectCollision));
                }
            }
            Err(error) => return Err(other(error)),
        }
        let mut touched_key = kind.as_bytes().to_vec();
        touched_key.extend_from_slice(key);
        let touched = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        self.scope
            .set_record(
                "object-touched",
                &touched_key,
                Some(touched.to_le_bytes().to_vec()),
            )
            .map_err(other)
    }

    fn prune(&self, kind: &str, key: &[u8], keep_newer: SystemTime) -> OpStoreResult<()> {
        let mut touched_key = kind.as_bytes().to_vec();
        touched_key.extend_from_slice(key);
        let Some(bytes) = self
            .scope
            .record("object-touched", &touched_key)
            .map_err(other)?
        else {
            // Missing provenance is not permission to delete historical data.
            return Ok(());
        };
        let Ok(encoded) = <[u8; 16]>::try_from(bytes.as_slice()) else {
            return Err(other(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid operation object timestamp",
            )));
        };
        let Ok(cutoff) = keep_newer.duration_since(UNIX_EPOCH) else {
            return Ok(());
        };
        if u128::from_le_bytes(encoded) <= cutoff.as_nanos() {
            self.scope.remove_object(kind, key).map_err(other)?;
            self.scope
                .set_record("object-touched", &touched_key, None)
                .map_err(other)?;
        }
        Ok(())
    }
}

#[async_trait]
impl OpStore for ManagedOpStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn root_operation_id(&self) -> &OperationId {
        &self.root_operation_id
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        if id == &self.root_view_id {
            return Ok(View::make_root(self.root_data.root_commit_id.clone()));
        }
        let bytes = self.read("view", id)?;
        let proto = proto::View::decode(bytes.as_slice()).map_err(|error| read_error(id, error))?;
        view_from_proto(proto).map_err(|error| read_error(id, error))
    }

    async fn write_view(&self, contents: &View) -> OpStoreResult<ViewId> {
        let id = ViewId::new(blake2b_hash(contents).to_vec());
        self.write(
            "view",
            id.as_bytes(),
            view_to_proto(contents).encode_to_vec(),
            |bytes| {
                proto::View::decode(bytes)
                    .ok()
                    .and_then(|view| view_from_proto(view).ok())
                    .is_some_and(|view| &view == contents)
            },
        )?;
        Ok(id)
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        if id == &self.root_operation_id {
            return Ok(Operation::make_root(self.root_view_id.clone()));
        }
        let bytes = self.read("operation", id)?;
        let proto =
            proto::Operation::decode(bytes.as_slice()).map_err(|error| read_error(id, error))?;
        let mut operation = operation_from_proto(proto).map_err(|error| read_error(id, error))?;
        if operation.parents.is_empty() {
            operation.parents.push(self.root_operation_id.clone());
        }
        Ok(operation)
    }

    async fn write_operation(&self, contents: &Operation) -> OpStoreResult<OperationId> {
        assert!(!contents.parents.is_empty());
        let id = OperationId::new(blake2b_hash(contents).to_vec());
        self.write(
            "operation",
            id.as_bytes(),
            operation_to_proto(contents).encode_to_vec(),
            |bytes| {
                proto::Operation::decode(bytes)
                    .ok()
                    .and_then(|operation| operation_from_proto(operation).ok())
                    .is_some_and(|mut operation| {
                        if operation.parents.is_empty() {
                            operation.parents.push(self.root_operation_id.clone());
                        }
                        &operation == contents
                    })
            },
        )?;
        Ok(id)
    }

    async fn resolve_operation_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        // The final half-byte, if present, is filtered after the indexed prefix.
        let hex = prefix.hex();
        let complete_bytes = &prefix.lower_bound_bytes()[..hex.len() / 2];
        let mut found = prefix
            .matches(&self.root_operation_id)
            .then(|| self.root_operation_id.clone());
        for key in self
            .scope
            .object_keys("operation", complete_bytes)
            .map_err(other)?
        {
            if key.len() != 64 {
                continue;
            }
            let id = OperationId::new(key);
            if !prefix.matches(&id) {
                continue;
            }
            if found.is_some() {
                return Ok(PrefixResolution::AmbiguousMatch);
            }
            found = Some(id);
        }
        Ok(found.map_or(PrefixResolution::NoMatch, PrefixResolution::SingleMatch))
    }

    async fn gc(&self, head_ids: &[OperationId], keep_newer: SystemTime) -> OpStoreResult<()> {
        let mut pending = head_ids.to_vec();
        let mut operations = HashSet::new();
        let mut views = HashSet::new();
        while let Some(id) = pending.pop() {
            if !operations.insert(id.clone()) {
                continue;
            }
            let operation = self.read_operation(&id).await?;
            pending.extend(operation.parents);
            views.insert(operation.view_id);
        }
        for key in self.scope.object_keys("operation", b"").map_err(other)? {
            if !operations.contains(&OperationId::new(key.clone())) {
                self.prune("operation", &key, keep_newer)?;
            }
        }
        for key in self.scope.object_keys("view", b"").map_err(other)? {
            if !views.contains(&ViewId::new(key.clone())) {
                self.prune("view", &key, keep_newer)?;
            }
        }
        Ok(())
    }
}

fn read_error(
    id: &impl jj_core::object_id::ObjectId,
    error: impl std::error::Error + Send + Sync + 'static,
) -> OpStoreError {
    OpStoreError::ReadObject {
        object_type: id.object_type(),
        hash: id.hex(),
        source: Box::new(error),
    }
}

fn other(error: impl std::error::Error + Send + Sync + 'static) -> OpStoreError {
    OpStoreError::Other(Box::new(error))
}

#[cfg(test)]
mod tests {
    use jj_core::backend::CommitId;
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;

    use super::*;

    #[test]
    fn imported_wire_encodings_can_be_reused_without_replacing_history() -> testutils::TestResult {
        pollster::block_on(async {
            let file = tempfile::NamedTempFile::new()?;
            let metadata = MetadataStore::initialize(file.path())?;
            let owner = metadata.session()?;
            let scope = owner.scope(ROOT, ROOT);
            let store = ManagedOpStore::new(
                scope.clone(),
                RootOperationData {
                    root_commit_id: CommitId::from_bytes(&[1; 20]),
                },
            );
            let view = View::make_root(CommitId::from_bytes(&[2; 20]));
            let view_id = ViewId::new(blake2b_hash(&view).to_vec());
            let mut wire_view = view_to_proto(&view);
            wire_view.has_git_refs_migrated_to_remote_tags = false;
            let view_bytes = wire_view.encode_to_vec();
            assert_ne!(view_bytes, view_to_proto(&view).encode_to_vec());
            let mut operation = Operation::make_root(view_id.clone());
            operation.parents.push(store.root_operation_id().clone());
            let operation_id = OperationId::new(blake2b_hash(&operation).to_vec());
            let mut operation_bytes = operation_to_proto(&operation).encode_to_vec();
            // Unknown protobuf field 99, varint 1, retained by history import.
            operation_bytes.extend_from_slice(&[0x98, 0x06, 0x01]);
            owner.begin()?;
            scope.insert_object("view", view_id.as_bytes(), view_bytes.clone())?;
            scope.insert_object(
                "operation",
                operation_id.as_bytes(),
                operation_bytes.clone(),
            )?;
            owner.commit()?;

            owner.begin()?;
            assert_eq!(store.read_view(&view_id).await?, view);
            assert_eq!(store.write_view(&view).await?, view_id);
            assert_eq!(store.read_operation(&operation_id).await?, operation);
            assert_eq!(store.write_operation(&operation).await?, operation_id);
            owner.commit()?;
            let snapshot = metadata.snapshot()?;
            for (kind, key, bytes) in [
                ("view", view_id.as_bytes(), view_bytes),
                ("operation", operation_id.as_bytes(), operation_bytes),
            ] {
                assert_eq!(snapshot.object(ROOT, kind, key)?, Some(bytes));
                let mut touched_key = kind.as_bytes().to_vec();
                touched_key.extend_from_slice(key);
                assert!(
                    snapshot
                        .record(ROOT, ROOT, "object-touched", &touched_key)?
                        .is_some()
                );
            }
            Ok(())
        })
    }

    #[test]
    fn different_or_invalid_objects_still_reject_semantic_id_collisions() -> testutils::TestResult {
        pollster::block_on(async {
            for invalid in [false, true] {
                let file = tempfile::NamedTempFile::new()?;
                let metadata = MetadataStore::initialize(file.path())?;
                let owner = metadata.session()?;
                let scope = owner.scope(ROOT, ROOT);
                let store = ManagedOpStore::new(
                    scope.clone(),
                    RootOperationData {
                        root_commit_id: CommitId::from_bytes(&[1; 20]),
                    },
                );
                let view = View::make_root(CommitId::from_bytes(&[2; 20]));
                let view_id = ViewId::new(blake2b_hash(&view).to_vec());
                let bytes = if invalid {
                    vec![0xff]
                } else {
                    view_to_proto(&View::make_root(CommitId::from_bytes(&[3; 20]))).encode_to_vec()
                };
                owner.begin()?;
                scope.insert_object("view", view_id.as_bytes(), bytes.clone())?;
                owner.commit()?;
                owner.begin()?;
                assert!(matches!(
                    store.write_view(&view).await,
                    Err(OpStoreError::Other(error))
                        if matches!(error.downcast_ref::<MetadataError>(), Some(MetadataError::ObjectCollision))
                ));
                assert_eq!(scope.object("view", view_id.as_bytes())?, Some(bytes));
                assert!(scope.record_keys("object-touched", b"")?.is_empty());
                owner.abort();
            }
            Ok(())
        })
    }

    #[test]
    fn readonly_owner_factory_never_upgrades_or_enables_writes() -> testutils::TestResult {
        use crate::store_factories::StoreFactories;
        use jj_local_util::metadata::MetadataError;

        let directory = testutils::new_temp_dir();
        let repository = directory.path();
        let database = repository.join("metadata.db");
        std::fs::File::create(&database)?;
        drop(MetadataStore::initialize(&database)?);
        {
            let factories = StoreFactories::empty();
            let owner = factories.owner_session_readonly(repository)?;
            assert!(matches!(owner.begin(), Err(MetadataError::ReadOnly)));
            assert!(std::sync::Arc::ptr_eq(
                &owner,
                &factories.owner_session(repository)?
            ));
            assert!(matches!(owner.begin(), Err(MetadataError::ReadOnly)));
        }
        {
            let connection = rusqlite::Connection::open(&database)?;
            connection.execute_batch(
                "ALTER TABLE metadata_records DROP COLUMN generation;
                 DROP TABLE metadata_record_deletions; PRAGMA user_version=1;",
            )?;
        }
        let before = std::fs::read(&database)?;
        let factories = StoreFactories::empty();
        assert!(matches!(
            factories.owner_session_readonly(repository),
            Err(MetadataError::Version(1))
        ));
        assert_eq!(std::fs::read(&database)?, before);
        // A failed read-only load must not poison a subsequent authorized upgrade.
        let owner = factories.owner_session(repository)?;
        assert!(owner.begin().is_ok());
        owner.abort();
        Ok(())
    }

    #[cfg(feature = "git")]
    #[test]
    fn repository_loaders_share_one_owner_publication_boundary() -> testutils::TestResult {
        use crate::default_backend_factories::default_backend_factories;
        use crate::managed_workspace_store::ManagedWorkspaceStore;
        use crate::repo::RepoLoader;
        use crate::workspace::WorkspaceLoaderFactory as _;
        use crate::workspace_store::WorkspaceStore as _;
        use jj_core::backend::Backend as _;

        pollster::block_on(async {
            let directory = testutils::new_temp_dir();
            let metadata_dir = directory.path().join(".kk");
            let repository_path = metadata_dir.join("repo");
            std::fs::create_dir_all(&repository_path)?;
            let repository = repository_path.as_path();
            let database = repository.join("metadata.db");
            drop(std::fs::File::create(&database)?);
            let metadata = MetadataStore::initialize(&database)?;
            let factories = default_backend_factories();
            let owner = factories.owner_session(repository)?;
            let mut config = crate::config::StackedConfig::with_defaults();
            config.add_layer(crate::config::ConfigLayer::parse(
                crate::config::ConfigSource::User,
                "user.name='Test User'\nuser.email='test@example.invalid'\n",
            )?);
            let settings = crate::settings::UserSettings::from_config_and_home_dir(config, None)?;
            std::fs::create_dir(repository.join("store"))?;
            let backend = crate::git_backend::GitBackend::init_managed(
                &crate::default_backend_factories::git_backend_settings(&settings)?,
                &repository.join("store"),
                gix::hash::Kind::Sha1,
                owner.scope(ROOT, ROOT),
            )?;
            std::fs::create_dir(repository.join("index"))?;
            crate::default_index::DefaultIndexStore::init(&repository.join("index"))?;
            for (store, kind) in [
                ("store", crate::git_backend::GitBackend::MANAGED_NAME),
                ("op_store", ManagedOpStore::NAME),
                ("op_heads", ManagedOpHeadsStore::NAME),
                ("workspace_store", ManagedWorkspaceStore::NAME),
                ("index", crate::default_index::DefaultIndexStore::NAME),
            ] {
                std::fs::create_dir_all(repository.join(store))?;
                std::fs::write(repository.join(store).join("type"), kind)?;
            }
            let objects = ManagedOpStore::new(
                owner.scope(ROOT, ROOT),
                RootOperationData {
                    root_commit_id: backend.root_commit_id().clone(),
                },
            );
            let heads = ManagedOpHeadsStore::new(owner.scope(ROOT, ROOT));
            let view_id = objects
                .write_view(&View::make_root(backend.root_commit_id().clone()))
                .await?;
            let mut operation = Operation::make_root(view_id);
            operation.parents.push(objects.root_operation_id().clone());
            let first_id = objects.write_operation(&operation).await?;
            heads
                .update_op_heads(std::slice::from_ref(objects.root_operation_id()), &first_id)
                .await?;
            let workspace_name = crate::ref_name::WorkspaceName::DEFAULT;
            let workspaces =
                ManagedWorkspaceStore::new(repository.to_owned(), owner.scope(ROOT, ROOT));
            workspaces.add(workspace_name, directory.path())?;
            let workspace_id = workspaces.workspace_id(workspace_name)?.unwrap();
            let state_path = metadata_dir.join("working_copy");
            std::fs::create_dir(&state_path)?;
            let store = crate::store::Store::new(
                Box::new(backend),
                crate::signing_factory::signer_from_settings(&settings)?,
                settings.merge_options()?,
            );
            let working_copy = crate::local_working_copy::LocalWorkingCopy::init_managed(
                store,
                directory.path().to_owned(),
                state_path.clone(),
                first_id.clone(),
                workspace_name.to_owned(),
                &settings,
                owner.scope(ROOT, workspace_id),
            )?;
            drop(working_copy);
            std::fs::write(state_path.join("owner"), workspace_id)?;
            std::fs::write(
                state_path.join("type"),
                crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME,
            )?;
            factories.finish_owner_metadata(true)?;
            let workspace = crate::workspace::DefaultWorkspaceLoaderFactory
                .create(directory.path())?
                .load(
                    &settings,
                    &factories,
                    &crate::default_backend_factories::default_working_copy_factories(),
                )?;
            assert_eq!(workspace.working_copy().workspace_name(), workspace_name);
            assert_eq!(workspace.working_copy().operation_id(), &first_id);
            assert!(!state_path.join("checkout").exists());
            assert!(!state_path.join("tree_state").exists());
            let first = factories.load_repo(&settings, repository)?;
            let second = factories.load_repo(&settings, repository)?;
            assert!(std::sync::Arc::ptr_eq(
                first.owner_metadata().unwrap(),
                second.owner_metadata().unwrap()
            ));
            assert_eq!(first.load_at_head(None).await?.op_id(), &first_id);
            operation.parents = vec![first_id.clone()];
            operation.metadata.description = "prepared owner update".to_owned();
            let next_id = first.op_store().write_operation(&operation).await?;
            first
                .op_heads_store()
                .update_op_heads(std::slice::from_ref(&first_id), &next_id)
                .await?;
            assert_eq!(second.load_at_head(None).await?.op_id(), &next_id);
            assert!(
                metadata
                    .snapshot()?
                    .record(ROOT, ROOT, "op-heads", next_id.as_bytes())?
                    .is_none()
            );
            factories.finish_owner_metadata(false)?;
            assert_eq!(second.load_at_head(None).await?.op_id(), &first_id);
            let next_id = first.op_store().write_operation(&operation).await?;
            first
                .op_heads_store()
                .update_op_heads(std::slice::from_ref(&first_id), &next_id)
                .await?;
            factories.finish_owner_metadata(true)?;
            let fresh_factories = default_backend_factories();
            let fresh = fresh_factories.load_repo(&settings, repository)?;
            assert_eq!(fresh.load_at_head(None).await?.op_id(), &next_id);
            assert_eq!(metadata.snapshot()?.generation(), 2);
            Ok(())
        })
    }

    #[test]
    fn operations_use_shared_preparation_and_preserve_existing_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        pollster::block_on(async {
            let file = tempfile::NamedTempFile::new()?;
            let metadata = MetadataStore::initialize(file.path())?;
            let owner = metadata.session()?;
            let heads = ManagedOpHeadsStore::new(owner.scope(ROOT, ROOT));
            let store = ManagedOpStore::new(
                owner.scope(ROOT, ROOT),
                RootOperationData {
                    root_commit_id: CommitId::from_bytes(&[1; 20]),
                },
            );
            // The synthetic root is never stored as a database object, but it
            // participates in prefix resolution just like persisted operations.
            for prefix in ["0", "000000000000", &"0".repeat(128)] {
                assert_eq!(
                    store
                        .resolve_operation_id_prefix(&HexPrefix::try_from_hex(prefix).unwrap())
                        .await?,
                    PrefixResolution::SingleMatch(store.root_operation_id().clone())
                );
            }
            let view = View::make_root(CommitId::from_bytes(&[2; 20]));
            owner.begin()?;
            let view_id = store.write_view(&view).await?;
            assert_eq!(view_id, ViewId::new(blake2b_hash(&view).to_vec()));
            let mut operation = Operation::make_root(view_id.clone());
            operation.parents.push(store.root_operation_id().clone());
            let operation_id = store.write_operation(&operation).await?;
            assert_eq!(
                heads.get_op_heads().await?,
                vec![store.root_operation_id().clone()]
            );
            heads
                .update_op_heads(
                    std::slice::from_ref(store.root_operation_id()),
                    &operation_id,
                )
                .await?;
            assert_eq!(store.read_operation(&operation_id).await?, operation);
            assert_eq!(
                metadata
                    .snapshot()?
                    .object(ROOT, "operation", operation_id.as_bytes())?,
                None
            );
            assert_eq!(owner.commit()?, 1);
            assert_eq!(heads.get_op_heads().await?, vec![operation_id.clone()]);
            assert_eq!(store.read_view(&view_id).await?, view);
            assert_eq!(
                store
                    .resolve_operation_id_prefix(&HexPrefix::try_from_hex("").unwrap())
                    .await?,
                PrefixResolution::AmbiguousMatch
            );
            assert_eq!(
                store
                    .resolve_operation_id_prefix(
                        &HexPrefix::try_from_hex(&operation_id.hex()[..7]).unwrap()
                    )
                    .await?,
                PrefixResolution::SingleMatch(operation_id.clone())
            );
            owner.begin()?;
            let mut unreachable = operation.clone();
            unreachable.metadata.description = "unreachable".to_owned();
            let unreachable_id = store.write_operation(&unreachable).await?;
            owner.commit()?;
            owner.begin()?;
            store
                .gc(std::slice::from_ref(&operation_id), UNIX_EPOCH)
                .await?;
            owner.commit()?;
            assert!(store.read_operation(&unreachable_id).await.is_ok());
            owner.begin()?;
            store
                .gc(
                    std::slice::from_ref(&operation_id),
                    SystemTime::now() + std::time::Duration::from_secs(1),
                )
                .await?;
            owner.commit()?;
            assert!(matches!(
                store.read_operation(&unreachable_id).await,
                Err(OpStoreError::ObjectNotFound { .. })
            ));
            assert_eq!(store.read_operation(&operation_id).await?, operation);
            Ok(())
        })
    }
}
