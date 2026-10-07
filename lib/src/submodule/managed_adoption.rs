// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Source-owner exclusion during a root-coordinated repository adoption.

use std::io;
use std::path::Path;
use std::sync::Arc;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::ExportedObject;
use jj_local_util::metadata::ExportedRecord;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataExport;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::MetadataStore;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

pub mod alias;
pub mod alias_plan;
pub mod cache_moves;
pub mod cache_registry;
pub mod external_objects;
pub mod inventory;
pub mod metadata;
pub mod namespaces;
pub mod native_links;
pub mod native_moves;
pub mod owner_checkout;
pub mod registration;
pub mod retirement;
pub mod transfer;
pub mod workspace_locks;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryIdentity {
    path: Vec<u8>,
    directory: [u8; 16],
    database: [u8; 16],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum HandoffKind {
    #[serde(rename = "module-owner-handoff")]
    ModuleOwnerHandoff,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffIntent {
    kind: HandoffKind,
    version: u32,
    source: RepositoryIdentity,
    destination: RepositoryIdentity,
    module: Identity,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveManifest {
    intent: HandoffIntent,
    generation: i64,
    objects: usize,
    records: usize,
}

const ARCHIVE_MANIFEST: &str = "adopted-owner-manifest-v1";
const ARCHIVE_OBJECTS: &str = "adopted-owner-objects-v1";
const ARCHIVE_RECORDS: &str = "adopted-owner-records-v1";

/// A frozen source owner. Dropping this handle does not reopen source writes.
/// The destination coordinator must journal the returned token before moving
/// native stores or retiring source metadata. Source aliases and external config
/// files require their own inventory and locks before the destination can publish.
pub struct SourceHandoff {
    owner: MetadataSession,
    intent: HandoffIntent,
    token: Identity,
    export: MetadataExport,
    _lock: Arc<FileLock>,
}

impl SourceHandoff {
    /// Freezes published source state, rejecting an intervening unscoped writer.
    /// The caller already holds the destination owner's maintenance lock.
    pub fn prepare(source: &Path, destination: &Path, module: Identity) -> io::Result<Self> {
        let intent = handoff_intent(source, destination, module)?;
        let store =
            MetadataStore::load(&source.join("metadata.db"), true).map_err(io::Error::other)?;
        let owner = store.session().map_err(io::Error::other)?;
        let lock = try_source_lock(source)?;
        // Capture before begin/checkpoint. Global generation checks cover writers
        // that do not participate in the filesystem lock.
        let export = store
            .snapshot()
            .map_err(io::Error::other)?
            .export()
            .map_err(io::Error::other)?;
        if handoff_intent(source, destination, module)? != intent {
            return Err(io::Error::other("Adoption repository was replaced"));
        }
        owner.begin().map_err(io::Error::other)?;
        let token = owner
            .prepare_filesystem(&serde_json::to_vec(&intent)?)
            .map_err(io::Error::other)?;
        Ok(Self {
            owner,
            intent,
            token,
            export,
            _lock: lock,
        })
    }

    /// Cancel an abandoned source gate before a retried command inventories it.
    /// The destination lock excludes a transfer reaching its first checkpoint
    /// while we prove that no destination preparation or archive owns this gate.
    pub fn recover_unpublished(source: &Path, destination: &MetadataSession) -> io::Result<()> {
        let _destination_lock = destination.lock_filesystem().map_err(io::Error::other)?;
        let store =
            MetadataStore::load(&source.join("metadata.db"), true).map_err(io::Error::other)?;
        let Some(pending) = store.pending_preparation().map_err(io::Error::other)? else {
            return Ok(());
        };
        let intent: HandoffIntent = serde_json::from_slice(&pending.intent)?;
        let database = destination
            .scope(ROOT, ROOT)
            .database_path()
            .map_err(io::Error::other)?;
        let repository = database
            .parent()
            .ok_or_else(|| io::Error::other("Missing destination owner"))?;
        if handoff_intent(source, repository, intent.module)? != intent {
            return Err(io::Error::other(
                "Source handoff belongs to another adoption",
            ));
        }
        let gate = Self::resume_at(source, intent)?;
        if gate.token() != pending.token {
            return Err(io::Error::other("Source handoff changed during recovery"));
        }
        gate.cancel_unpublished(destination)
    }

    /// Resumes the same source gate without publishing or removing it.
    /// A different destination, module, repository inode or database is rejected.
    pub fn resume(source: &Path, destination: &Path, module: Identity) -> io::Result<Self> {
        let expected = handoff_intent(source, destination, module)?;
        Self::resume_at(source, expected)
    }

    // The journal's original path remains part of the handoff identity, while
    // retirement relocates the exact same directory and database inodes.
    fn resume_at(source: &Path, expected: HandoffIntent) -> io::Result<Self> {
        let store =
            MetadataStore::load(&source.join("metadata.db"), true).map_err(io::Error::other)?;
        let owner = store.session().map_err(io::Error::other)?;
        let lock = try_source_lock(source)?;
        let pending = owner
            .pending_preparation()
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("Source owner has no adoption preparation"))?;
        let intent: HandoffIntent = serde_json::from_slice(&pending.intent)?;
        let mut actual = repository_identity(source)?;
        actual.path.clone_from(&expected.source.path);
        let destination = jj_local_util::file_util::path_from_bytes(&expected.destination.path)
            .map_err(io::Error::other)?;
        if intent != expected
            || actual != expected.source
            || repository_identity(destination)? != expected.destination
        {
            return Err(io::Error::other(
                "Source adoption target or repository changed",
            ));
        }
        owner
            .resume_preparation(pending.token)
            .map_err(io::Error::other)?;
        let export = owner.export_prepared().map_err(io::Error::other)?;
        Ok(Self {
            owner,
            intent: expected,
            token: pending.token,
            export,
            _lock: lock,
        })
    }

    /// Preserves every original namespace in the destination owner's transaction.
    /// This is an immutable recovery archive; the coordinator separately maps
    /// active module/workspace state. No source records or destination heads are
    /// changed. Abort the destination transaction on any failure.
    pub fn stage_archive(&self, destination: &MetadataSession) -> io::Result<()> {
        let scope = destination.scope(ROOT, ROOT);
        let database = scope.database_path().map_err(io::Error::other)?;
        let repository = database
            .parent()
            .ok_or_else(|| io::Error::other("Missing owner directory"))?;
        if repository_identity(repository)? != self.intent.destination {
            return Err(io::Error::other(
                "Adoption archive belongs to a different destination",
            ));
        }
        for object in &self.export.objects {
            let mut key = self.token.to_vec();
            key.extend(serde_json::to_vec(&(
                object.module,
                &object.kind,
                &object.key,
            ))?);
            scope
                .insert_object(ARCHIVE_OBJECTS, &key, object.value.clone())
                .map_err(io::Error::other)?;
        }
        for record in &self.export.records {
            let mut key = self.token.to_vec();
            key.extend(serde_json::to_vec(&(
                record.module,
                record.workspace,
                &record.kind,
                &record.key,
            ))?);
            scope
                .insert_object(ARCHIVE_RECORDS, &key, record.value.clone())
                .map_err(io::Error::other)?;
        }
        let manifest = ArchiveManifest {
            intent: self.intent.clone(),
            generation: self.export.generation,
            objects: self.export.objects.len(),
            records: self.export.records.len(),
        };
        scope
            .insert_object(
                ARCHIVE_MANIFEST,
                &self.token,
                serde_json::to_vec(&manifest)?,
            )
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Identity recorded in the destination's durable adoption journal.
    pub fn token(&self) -> Identity {
        self.token
    }

    /// Complete published source namespaces, excluding unpublished preparations.
    pub fn export(&self) -> &MetadataExport {
        &self.export
    }

    /// Reopens source writes after a pre-transfer failure. The caller holds the
    /// destination maintenance lock and has aborted its provisional metadata.
    /// A prepared or published destination must recover the transfer instead.
    /// Publishing the empty source gate advances its generation, invalidating
    /// unscoped writers that captured the source before it was frozen. Scoped
    /// writers retain their normal conflict checks against unchanged source data.
    pub fn cancel_unpublished(self, destination: &MetadataSession) -> io::Result<()> {
        let scope = destination.scope(ROOT, ROOT);
        let database = scope.database_path().map_err(io::Error::other)?;
        let repository = database
            .parent()
            .ok_or_else(|| io::Error::other("Missing destination owner directory"))?;
        let source = jj_local_util::file_util::path_from_bytes(&self.intent.source.path)
            .map_err(io::Error::other)?;
        if handoff_intent(source, repository, self.intent.module)? != self.intent {
            return Err(io::Error::other("Adoption cancellation target changed"));
        }
        if destination
            .pending_preparation()
            .map_err(io::Error::other)?
            .is_some()
            || scope
                .object(ARCHIVE_MANIFEST, &self.token)
                .map_err(io::Error::other)?
                .is_some()
        {
            return Err(io::Error::other("Destination adoption must be recovered"));
        }
        self.owner.commit().map_err(io::Error::other)?;
        Ok(())
    }
}

impl Drop for SourceHandoff {
    fn drop(&mut self) {
        // Abort closes a durably prepared session but deliberately keeps its gate.
        self.owner.abort();
    }
}

fn try_source_lock(source: &Path) -> io::Result<Arc<FileLock>> {
    // The private source session is unscoped, so publishing its gate does not
    // reacquire this lock. Never wait while holding the destination owner's lock:
    // opposing transfers must fail rather than wait on each other indefinitely.
    FileLock::try_lock(source.join("managed-filesystem.lock"))
        .map_err(io::Error::other)?
        .map(Arc::new)
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "Source owner is busy"))
}

/// Reads the source archive from published or recovered destination preparation.
/// Lookup is indexed by handoff token and never opens the retired source store.
pub fn archived_export(
    owner: &MetadataSession,
    token: Identity,
) -> io::Result<Option<MetadataExport>> {
    let scope = owner.scope(ROOT, ROOT);
    let Some(bytes) = scope
        .object(ARCHIVE_MANIFEST, &token)
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let manifest: ArchiveManifest = serde_json::from_slice(&bytes)?;
    if manifest.intent.version != 1 || manifest.intent.module == ROOT || manifest.generation < 0 {
        return Err(io::Error::other("Invalid adopted owner archive"));
    }
    let mut objects = Vec::new();
    for (key, value) in scope
        .objects(ARCHIVE_OBJECTS, &token)
        .map_err(io::Error::other)?
    {
        let (module, kind, key): (Identity, String, Vec<u8>) =
            serde_json::from_slice(&key[token.len()..])?;
        objects.push(ExportedObject {
            module,
            kind,
            key,
            value,
        });
    }
    let mut records = Vec::new();
    for (key, value) in scope
        .objects(ARCHIVE_RECORDS, &token)
        .map_err(io::Error::other)?
    {
        let (module, workspace, kind, key): (Identity, Identity, String, Vec<u8>) =
            serde_json::from_slice(&key[token.len()..])?;
        records.push(ExportedRecord {
            module,
            workspace,
            kind,
            key,
            value,
        });
    }
    if objects.len() != manifest.objects || records.len() != manifest.records {
        return Err(io::Error::other("Incomplete adopted owner archive"));
    }
    objects.sort_by(|a, b| (&a.module, &a.kind, &a.key).cmp(&(&b.module, &b.kind, &b.key)));
    records.sort_by(|a, b| {
        (&a.module, &a.workspace, &a.kind, &a.key).cmp(&(&b.module, &b.workspace, &b.kind, &b.key))
    });
    Ok(Some(MetadataExport {
        generation: manifest.generation,
        objects,
        records,
    }))
}

fn handoff_intent(
    source: &Path,
    destination: &Path,
    module: Identity,
) -> io::Result<HandoffIntent> {
    let source = repository_identity(source)?;
    let destination = repository_identity(destination)?;
    if source.path == destination.path || source.database == destination.database || module == ROOT
    {
        return Err(io::Error::other(
            "Adoption requires distinct owners and a module identity",
        ));
    }
    Ok(HandoffIntent {
        kind: HandoffKind::ModuleOwnerHandoff,
        version: 1,
        source,
        destination,
        module,
    })
}

fn repository_identity(path: &Path) -> io::Result<RepositoryIdentity> {
    let path = std::fs::canonicalize(path)?;
    if !path.is_dir() || !path.join("metadata.db").symlink_metadata()?.is_file() {
        return Err(io::Error::other(
            "Adoption requires an owner metadata directory",
        ));
    }
    MetadataStore::load(&path.join("metadata.db"), false).map_err(io::Error::other)?;
    Ok(RepositoryIdentity {
        path: path_to_bytes(&path).map_err(io::Error::other)?.to_vec(),
        directory: FileIdentity::from_symlink_path(&path)?.persistent_id()?,
        database: FileIdentity::from_symlink_path(&path.join("metadata.db"))?.persistent_id()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database(root: &Path, name: &str) -> io::Result<(std::path::PathBuf, MetadataStore)> {
        let path = root.join(name);
        std::fs::create_dir(&path)?;
        std::fs::File::create(path.join("metadata.db"))?;
        let store =
            MetadataStore::initialize(&path.join("metadata.db")).map_err(io::Error::other)?;
        Ok((path, store))
    }

    #[test]
    fn orphan_recovery_preserves_foreign_and_prepared_transfers() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (source, store) = database(directory.path(), "source")?;
        let (destination, target) = database(directory.path(), "destination")?;
        let (_, foreign) = database(directory.path(), "foreign")?;
        let owner = target.session()?;
        let before = store.snapshot()?.export()?;
        drop(SourceHandoff::prepare(&source, &destination, [5; 16])?);
        assert!(SourceHandoff::recover_unpublished(&source, &foreign.session()?).is_err());
        let busy = FileLock::lock(source.join("managed-filesystem.lock"))?;
        assert!(SourceHandoff::recover_unpublished(&source, &owner).is_err());
        drop(busy);
        SourceHandoff::recover_unpublished(&source, &owner)?;
        SourceHandoff::recover_unpublished(&source, &owner)?;
        let after = store.snapshot()?.export()?;
        assert_eq!(before.objects, after.objects);
        assert_eq!(before.records, after.records);
        let gate = SourceHandoff::prepare(&source, &destination, [6; 16])?;
        owner.begin()?;
        gate.stage_archive(&owner)?;
        owner.prepare_filesystem(b"destination checkpoint")?;
        drop(gate);
        assert!(SourceHandoff::recover_unpublished(&source, &owner).is_err());
        owner.commit()?;
        assert!(SourceHandoff::recover_unpublished(&source, &owner).is_err());
        assert!(store.pending_preparation()?.is_some());
        Ok(())
    }

    #[test]
    fn cancellation_reopens_source_only_before_destination_preparation() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (source, store) = database(directory.path(), "source")?;
        let (destination, target) = database(directory.path(), "destination")?;
        let target_owner = target.session()?;
        let _lock = target_owner.lock_filesystem()?;
        let before = store.snapshot()?.export()?;
        let stale = store.session()?;
        stale.begin()?;
        stale
            .scope(ROOT, ROOT)
            .set_record("stale", b"", Some(vec![1]))?;
        let gate = SourceHandoff::prepare(&source, &destination, [5; 16])?;
        target_owner.begin()?;
        gate.stage_archive(&target_owner)?;
        assert!(gate.cancel_unpublished(&target_owner).is_err());
        target_owner.abort();
        let gate = SourceHandoff::resume(&source, &destination, [5; 16])?;
        gate.cancel_unpublished(&target_owner)?;
        assert!(stale.commit().is_err());
        let after = store.snapshot()?.export()?;
        assert_eq!(after.objects, before.objects);
        assert_eq!(after.records, before.records);
        assert_eq!(after.generation, before.generation + 1);
        assert!(store.pending_preparation()?.is_none());
        let fresh = store.session()?;
        fresh.begin()?;
        fresh
            .scope(ROOT, ROOT)
            .set_record("fresh", b"", Some(vec![2]))?;
        fresh.commit()?;

        let gate = SourceHandoff::prepare(&source, &destination, [5; 16])?;
        target_owner.begin()?;
        gate.stage_archive(&target_owner)?;
        let token = gate.token();
        target_owner.prepare_filesystem(b"destination transfer")?;
        assert!(gate.cancel_unpublished(&target_owner).is_err());
        target_owner.commit()?;
        let gate = SourceHandoff::resume(&source, &destination, [5; 16])?;
        assert_eq!(gate.token(), token);
        assert!(gate.cancel_unpublished(&target_owner).is_err());
        assert!(store.pending_preparation()?.is_some());
        Ok(())
    }

    #[test]
    fn source_gate_survives_drop_and_reopen_without_publishing() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (source, store) = database(directory.path(), "source")?;
        let (destination, target) = database(directory.path(), "destination")?;
        let owner = store.session()?;
        owner.begin()?;
        owner
            .scope([1; 16], [2; 16])
            .set_record("opaque", &[0, 255], Some(vec![3]))?;
        owner.commit()?;
        let expected = store.snapshot()?.export()?;
        let target_before = target.snapshot()?.export()?;
        let old_writer = store.session()?;
        old_writer.begin()?;
        old_writer
            .scope(ROOT, ROOT)
            .set_record("old-writer", b"", Some(vec![4]))?;
        let gate = SourceHandoff::prepare(&source, &destination, [5; 16])?;
        let token = gate.token();
        assert_eq!(gate.export(), &expected);
        assert!(old_writer.commit().is_err());
        assert_eq!(target.snapshot()?.export()?, target_before);
        drop(gate);
        let reopened = MetadataStore::load(&source.join("metadata.db"), true)?;
        let late_writer = reopened.session()?;
        late_writer.begin()?;
        late_writer
            .scope(ROOT, ROOT)
            .set_record("late-writer", b"", Some(vec![6]))?;
        assert!(late_writer.commit().is_err());
        assert!(SourceHandoff::prepare(&source, &destination, [5; 16]).is_err());
        let recovered = SourceHandoff::resume(&source, &destination, [5; 16])?;
        assert_eq!(recovered.token(), token);
        assert_eq!(recovered.export(), &expected);
        assert_eq!(store.snapshot()?.generation(), expected.generation);
        assert_eq!(target.snapshot()?.export()?, target_before);
        Ok(())
    }

    #[test]
    fn archive_survives_destination_recovery_and_source_retirement() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (source, store) = database(directory.path(), "source")?;
        let (destination, target) = database(directory.path(), "destination")?;
        let source_owner = store.session()?;
        source_owner.begin()?;
        for module in [ROOT, [1; 16], [255; 16]] {
            for workspace in [ROOT, [2; 16], [254; 16]] {
                let scope = source_owner.scope(module, workspace);
                scope.set_record("future-kind", &[0, 255], Some(vec![0, 254, 0]))?;
            }
            source_owner.scope(module, ROOT).insert_object(
                "future-object",
                &[255, 0],
                vec![0, 253],
            )?;
        }
        source_owner.commit()?;
        let expected = store.snapshot()?.export()?;
        let gate = SourceHandoff::prepare(&source, &destination, [3; 16])?;
        let token = gate.token();
        let target_owner = target.session()?;
        for publish in [false, true] {
            target_owner.begin()?;
            gate.stage_archive(&target_owner)?;
            gate.stage_archive(&target_owner)?;
            assert_eq!(
                archived_export(&target_owner, token)?.as_ref(),
                Some(&expected)
            );
            assert!(archived_export(&target.session()?, token)?.is_none());
            if publish {
                let target_token = target_owner.prepare_filesystem(b"destination adoption")?;
                target_owner.abort();
                drop(gate);
                drop(source_owner);
                drop(store);
                std::fs::rename(&source, directory.path().join("retired-source"))?;
                let recovered = target.session()?;
                let _lock = recovered.lock_filesystem()?;
                recovered.resume_preparation(target_token)?;
                assert_eq!(
                    archived_export(&recovered, token)?.as_ref(),
                    Some(&expected)
                );
                recovered.commit()?;
                assert_eq!(
                    archived_export(&target.session()?, token)?.as_ref(),
                    Some(&expected)
                );
                return Ok(());
            } else {
                target_owner.abort();
                assert!(archived_export(&target_owner, token)?.is_none());
            }
        }
        unreachable!()
    }

    #[test]
    fn archive_rejects_wrong_destination_and_missing_rows() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (source, store) = database(directory.path(), "source")?;
        let (destination, target) = database(directory.path(), "destination")?;
        let (_other_path, other) = database(directory.path(), "other")?;
        let source_owner = store.session()?;
        source_owner.begin()?;
        source_owner
            .scope(ROOT, ROOT)
            .insert_object("opaque", b"key", vec![1])?;
        source_owner.commit()?;
        let gate = SourceHandoff::prepare(&source, &destination, [1; 16])?;
        let wrong_owner = other.session()?;
        wrong_owner.begin()?;
        assert!(gate.stage_archive(&wrong_owner).is_err());
        assert!(!wrong_owner.has_pending_changes());
        let target_owner = target.session()?;
        target_owner.begin()?;
        gate.stage_archive(&target_owner)?;
        let scope = target_owner.scope(ROOT, ROOT);
        let key = scope
            .object_keys(ARCHIVE_OBJECTS, &gate.token())?
            .pop()
            .unwrap();
        scope.remove_object(ARCHIVE_OBJECTS, &key)?;
        assert!(archived_export(&target_owner, gate.token()).is_err());
        target_owner.abort();
        assert!(archived_export(&target_owner, gate.token())?.is_none());
        Ok(())
    }

    #[test]
    fn source_resume_rejects_changed_target_and_preserves_gate() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (source, store) = database(directory.path(), "source")?;
        let (destination, _target) = database(directory.path(), "destination")?;
        let (other, _other) = database(directory.path(), "other")?;
        assert!(SourceHandoff::prepare(&source, &source, [1; 16]).is_err());
        assert!(SourceHandoff::prepare(&source, &destination, ROOT).is_err());
        assert!(store.pending_preparation()?.is_none());
        drop(SourceHandoff::prepare(&source, &destination, [1; 16])?);
        let pending = store.pending_preparation()?;
        assert!(SourceHandoff::resume(&source, &other, [1; 16]).is_err());
        assert!(SourceHandoff::resume(&source, &destination, [2; 16]).is_err());
        std::fs::rename(&destination, directory.path().join("saved-destination"))?;
        database(directory.path(), "destination")?;
        assert!(SourceHandoff::resume(&source, &destination, [1; 16]).is_err());
        assert_eq!(store.pending_preparation()?, pending);
        Ok(())
    }
}
