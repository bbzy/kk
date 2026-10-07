// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Active namespace staging after the complete source archive is durable.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataExport;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::ROOT;
use prost::Message as _;

use jj_local_working_copy::protos::local_working_copy::TreeState;

/// Explicit identity translation; every source namespace must have a destination.
/// Workspace mappings must be injective. Original IDs remain in the immutable
/// source archive and the coordinator's alias inventory, even for the primary
/// checkout that is attached to an existing owner workspace.
pub struct NamespaceMap {
    /// Source root and nested modules to registered destination modules.
    pub modules: BTreeMap<Identity, Identity>,
    /// Source workspaces to destination workspace namespaces; ROOT stays ROOT.
    pub workspaces: BTreeMap<Identity, Identity>,
}

/// Stages active data without publishing or changing files. The caller registers
/// destination modules and aliases, preserves the full source archive, and uses
/// fresh namespaces or an exact retry. Abort the destination on any error.
/// Native stores and checkout validation remain coordinator responsibilities.
pub fn stage(
    owner: &MetadataSession,
    export: &MetadataExport,
    mapping: &NamespaceMap,
    handoff: Identity,
) -> io::Result<()> {
    validate_mapping(export, mapping)?;
    for object in &export.objects {
        let module = if object.module == ROOT
            && matches!(
                object.kind.as_str(),
                super::ARCHIVE_MANIFEST | super::ARCHIVE_OBJECTS | super::ARCHIVE_RECORDS
            ) {
            ROOT
        } else {
            mapping.modules[&object.module]
        };
        owner
            .scope(module, ROOT)
            .insert_object(&object.kind, &object.key, object.value.clone())
            .map_err(io::Error::other)?;
    }
    for record in &export.records {
        // Registration remaps these root-wide links rather than retaining an
        // inactive copy under the newly adopted module.
        if record.module == ROOT
            && record.workspace == ROOT
            && (record.kind == "adopted-workspaces-v1"
                || record.kind == super::cache_registry::KIND)
        {
            continue;
        }
        let module = mapping.modules[&record.module];
        let workspace = mapping.workspaces[&record.workspace];
        let scope = owner.scope(module, workspace);
        // These proofs and owner-change associations belong to the old owner.
        // Their original bytes are retained in the archive, not reused actively.
        if matches!(record.kind.as_str(), "snapshot-proof" | "module-changes") {
            if record.kind == "snapshot-proof" {
                scope
                    .set_record(&record.kind, &record.key, None)
                    .map_err(io::Error::other)?;
            }
            continue;
        }
        let mut key = record.key.clone();
        let mut value = record.value.clone();
        match record.kind.as_str() {
            "history" if key == b"state" => {
                let state: crate::shallow::ShallowState = serde_json::from_slice(&value)?;
                value = serde_json::to_vec(&state)?;
            }
            "module-paths" => key = translated_module(&key, mapping)?.to_vec(),
            "placements" => value = translated_module(&value, mapping)?.to_vec(),
            "tree-metadata" if key.is_empty() => {
                let mut tree = TreeState::decode(value.as_slice()).map_err(io::Error::other)?;
                tree.watchman_clock = None;
                tree.conversion_fingerprint = None;
                value = tree.encode_to_vec();
                scope
                    .set_record("snapshot-proof", b"", None)
                    .map_err(io::Error::other)?;
            }
            "file-cache-token" if key.is_empty() => {
                let input = serde_json::to_vec(&(handoff, module, workspace, &value))?;
                value = crate::content_hash::blake2b_hash(&input)[..16].to_vec();
            }
            "module-checkout" if key.is_empty() => {
                let mut checkout: serde_json::Value = serde_json::from_slice(&value)?;
                checkout
                    .as_object_mut()
                    .ok_or_else(|| invalid("Invalid imported module checkout"))?
                    .insert("owner_change".to_owned(), serde_json::Value::Null);
                value = serde_json::to_vec(&checkout)?;
            }
            _ => {}
        }
        if scope
            .record(&record.kind, &key)
            .map_err(io::Error::other)?
            .is_some_and(|previous| previous != value)
        {
            return Err(invalid("Imported record conflicts with destination state"));
        }
        scope
            .set_record(&record.kind, &key, Some(value))
            .map_err(io::Error::other)?;
    }
    Ok(())
}

fn validate_mapping(export: &MetadataExport, mapping: &NamespaceMap) -> io::Result<()> {
    if mapping.modules.get(&ROOT).is_none()
        || mapping.modules.values().any(|id| *id == ROOT)
        || mapping.modules.values().collect::<BTreeSet<_>>().len() != mapping.modules.len()
        || mapping.workspaces.get(&ROOT) != Some(&ROOT)
        || mapping.workspaces.values().collect::<BTreeSet<_>>().len() != mapping.workspaces.len()
    {
        return Err(invalid(
            "Adoption namespace mapping is incomplete or aliases identities",
        ));
    }
    for object in &export.objects {
        if !mapping.modules.contains_key(&object.module) {
            return Err(invalid("Unmapped source module namespace"));
        }
    }
    for record in &export.records {
        if !mapping.modules.contains_key(&record.module)
            || !mapping.workspaces.contains_key(&record.workspace)
        {
            return Err(invalid("Unmapped source workspace namespace"));
        }
        if record.kind == "module-paths" {
            translated_module(&record.key, mapping)?;
        } else if record.kind == "placements" {
            translated_module(&record.value, mapping)?;
        }
    }
    Ok(())
}

fn translated_module(bytes: &[u8], mapping: &NamespaceMap) -> io::Result<Identity> {
    let id: Identity = bytes
        .try_into()
        .map_err(|_| invalid("Invalid imported placement identity"))?;
    if id == ROOT {
        return Err(invalid("Root cannot be a child placement"));
    }
    mapping
        .modules
        .get(&id)
        .copied()
        .ok_or_else(|| invalid("Unmapped imported placement"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use jj_local_util::metadata::MetadataStore;

    use super::*;
    use jj_local_working_copy::protos::local_working_copy::WatchmanClock;
    use jj_local_working_copy::protos::local_working_copy::watchman_clock;

    fn mapping() -> NamespaceMap {
        NamespaceMap {
            modules: BTreeMap::from([(ROOT, [4; 16]), ([3; 16], [5; 16])]),
            workspaces: BTreeMap::from([(ROOT, ROOT), ([2; 16], [6; 16])]),
        }
    }

    #[test]
    fn adopting_old_history_normalizes_active_record_without_changing_source()
    -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let source_file = tempfile::NamedTempFile::new_in(directory.path())?;
        let target_file = tempfile::NamedTempFile::new_in(directory.path())?;
        let source = MetadataStore::initialize(source_file.path())?;
        let target = MetadataStore::initialize(target_file.path())?;
        let old = br#"{"discarded":["previously-pruned"],"graph":null}"#.to_vec();
        let owner = source.session()?;
        owner.begin()?;
        owner
            .scope(ROOT, ROOT)
            .set_record("history", b"state", Some(old.clone()))?;
        owner.commit()?;
        let export = source.snapshot()?.export()?;
        let receiver = target.session()?;
        receiver.begin()?;
        stage(&receiver, &export, &mapping(), [7; 16])?;
        receiver.commit()?;
        assert_eq!(
            target
                .snapshot()?
                .record([4; 16], ROOT, "history", b"state")?,
            Some(b"{}".to_vec())
        );
        assert_eq!(
            source.snapshot()?.record(ROOT, ROOT, "history", b"state")?,
            Some(old)
        );
        Ok(())
    }

    #[test]
    fn remaps_nested_links_and_invalidates_old_owner_proofs_with_exact_retry()
    -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let source_file = tempfile::NamedTempFile::new_in(directory.path())?;
        let source = MetadataStore::initialize(source_file.path())?;
        let source_owner = source.session()?;
        source_owner.begin()?;
        let root = source_owner.scope(ROOT, [2; 16]);
        root.set_record("placements", b"nested", Some(vec![3; 16]))?;
        root.set_record("module-paths", &[3; 16], Some(b"nested".to_vec()))?;
        let tree = TreeState {
            tree_ids: vec![vec![7; 20]],
            watchman_clock: Some(WatchmanClock {
                watchman_clock: Some(watchman_clock::WatchmanClock::StringClock(
                    "old-clock".to_owned(),
                )),
            }),
            conversion_fingerprint: Some(42),
            pending_lfs_checkout: Some(vec![0, 255]),
            ..Default::default()
        };
        root.set_record("tree-metadata", b"", Some(tree.encode_to_vec()))?;
        root.set_record("file-cache-token", b"", Some(vec![8; 16]))?;
        root.set_record("snapshot-proof", b"", Some(b"old proof".to_vec()))?;
        let nested = source_owner.scope([3; 16], [2; 16]);
        nested.set_record("module-checkout", b"", Some(serde_json::to_vec(&serde_json::json!({"commit": vec![9; 20], "loaded": false, "owner_change": vec![10; 16]}))?))?;
        nested.set_record("module-changes", &[10; 16], Some(vec![9; 20]))?;
        nested.set_record("future-kind", &[255, 0], Some(vec![0, 255]))?;
        source_owner
            .scope([3; 16], ROOT)
            .insert_object("future-object", b"opaque", vec![11])?;
        source_owner.commit()?;
        let export = source.snapshot()?.export()?;
        let target_file = tempfile::NamedTempFile::new_in(directory.path())?;
        let target = MetadataStore::initialize(target_file.path())?;
        let owner = target.session()?;
        for publish in [false, true] {
            owner.begin()?;
            stage(&owner, &export, &mapping(), [12; 16])?;
            stage(&owner, &export, &mapping(), [12; 16])?;
            let root = owner.scope([4; 16], [6; 16]);
            assert_eq!(root.record("placements", b"nested")?, Some(vec![5; 16]));
            assert_eq!(
                root.record("module-paths", &[5; 16])?,
                Some(b"nested".to_vec())
            );
            assert!(root.record("module-paths", &[3; 16])?.is_none());
            let imported =
                TreeState::decode(root.record("tree-metadata", b"")?.unwrap().as_slice())?;
            assert_eq!(imported.tree_ids, tree.tree_ids);
            assert_eq!(imported.pending_lfs_checkout, tree.pending_lfs_checkout);
            assert!(imported.watchman_clock.is_none());
            assert!(imported.conversion_fingerprint.is_none());
            assert!(root.record("snapshot-proof", b"")?.is_none());
            assert_ne!(root.record("file-cache-token", b"")?, Some(vec![8; 16]));
            let nested = owner.scope([5; 16], [6; 16]);
            let checkout: serde_json::Value =
                serde_json::from_slice(&nested.record("module-checkout", b"")?.unwrap())?;
            assert!(checkout["owner_change"].is_null());
            assert_eq!(checkout["loaded"], false);
            assert!(nested.record("module-changes", &[10; 16])?.is_none());
            assert_eq!(nested.record("future-kind", &[255, 0])?, Some(vec![0, 255]));
            assert_eq!(
                owner
                    .scope([5; 16], ROOT)
                    .object("future-object", b"opaque")?,
                Some(vec![11])
            );
            assert!(target.snapshot()?.export()?.records.is_empty());
            if publish {
                owner.commit()?;
            } else {
                owner.abort();
            }
        }
        assert_eq!(source.snapshot()?.export()?, export);
        Ok(())
    }

    #[test]
    fn incomplete_or_colliding_maps_cannot_overwrite_destination() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let source_file = tempfile::NamedTempFile::new_in(directory.path())?;
        let source = MetadataStore::initialize(source_file.path())?;
        let source_owner = source.session()?;
        source_owner.begin()?;
        source_owner
            .scope(ROOT, [2; 16])
            .set_record("opaque", b"", Some(vec![1]))?;
        source_owner.commit()?;
        let export = source.snapshot()?.export()?;
        let target_file = tempfile::NamedTempFile::new_in(directory.path())?;
        let target = MetadataStore::initialize(target_file.path())?;
        let owner = target.session()?;
        owner.begin()?;
        owner
            .scope([4; 16], [6; 16])
            .set_record("opaque", b"", Some(vec![2]))?;
        owner.commit()?;
        let before = target.snapshot()?.export()?;
        owner.begin()?;
        let mut incomplete = mapping();
        incomplete.workspaces.remove(&[2; 16]);
        assert!(stage(&owner, &export, &incomplete, [12; 16]).is_err());
        assert!(!owner.has_pending_changes());
        let mut collision = mapping();
        collision.modules.insert([3; 16], [4; 16]);
        assert!(stage(&owner, &export, &collision, [12; 16]).is_err());
        assert!(!owner.has_pending_changes());
        assert!(stage(&owner, &export, &mapping(), [12; 16]).is_err());
        owner.abort();
        assert_eq!(target.snapshot()?.export()?, before);
        Ok(())
    }
}
