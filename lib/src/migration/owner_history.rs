// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Lossless operation-history staging for the owner-format migration.
//!
//! This does not switch storage formats or publish a transaction. The migration
//! coordinator must lock the legacy repository before inspection and keep it
//! locked through publication. On any error it must discard the staging session.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use jj_local_util::metadata::MetadataScope;
use prost::Message as _;

use super::MigrationError;
use super::Result;
use crate::backend::CommitId;
use crate::object_id::ObjectId as _;
use crate::op_store::OperationId;
use jj_simple_stores::protos::simple_op_store as proto;
use crate::simple_op_heads_store::SimpleOpHeadsStore;
use crate::simple_op_store::SimpleOpStore;
use crate::simple_op_store::operation_from_proto;
use crate::simple_op_store::view_from_proto;

/// Native commits referenced by every imported historical view and predecessor
/// map, including hidden commits absent from the current checkout.
///
/// A module migration must arrange GC retention for these roots before it can
/// publish the new format. These are history roots, not immutable shallow pins.
pub struct ImportedHistory {
    /// Historical commit roots requiring native-object retention.
    pub commit_roots: BTreeSet<CommitId>,
    /// Original operation heads, including concurrent heads when present.
    pub operation_heads: Vec<OperationId>,
    /// Number of physical operation and view objects preserved.
    pub object_count: usize,
}

/// Roots of the active views remain mandatory, unlike unavailable archive history.
pub(crate) fn required_roots(
    scope: &MetadataScope,
    heads: &[OperationId],
) -> Result<BTreeSet<CommitId>> {
    let inspect = || -> std::result::Result<_, Box<dyn std::error::Error>> {
        let mut roots = BTreeSet::new();
        for id in heads {
            if id.as_bytes().iter().all(|byte| *byte == 0) {
                continue;
            }
            let bytes = scope
                .object("operation", id.as_bytes())?
                .ok_or("Missing current operation")?;
            let operation = operation_from_proto(proto::Operation::decode(bytes.as_slice())?)?;
            if operation.view_id.as_bytes().iter().all(|byte| *byte == 0) {
                continue;
            }
            let bytes = scope
                .object("view", operation.view_id.as_bytes())?
                .ok_or("Missing current view")?;
            let view = view_from_proto(proto::View::decode(bytes.as_slice())?)?;
            roots.extend(
                crate::view::View::new(view, false)
                    .all_referenced_commit_ids()
                    .cloned(),
            );
        }
        Ok(roots)
    };
    inspect().map_err(|err| MigrationError(format!("Current history roots: {err}")))
}

struct HistoryObject {
    kind: &'static str,
    id: Vec<u8>,
    bytes: Vec<u8>,
    touched: u128,
}

/// Stages all legacy operation objects, not just the current head's ancestry.
///
/// Original bytes and IDs are retained even when decoding applies compatibility
/// defaults or skips unknown protobuf fields. Modification times preserve the
/// operation GC grace period. No source files or storage markers are modified.
/// The destination must be a fresh staging scope or an exact retry of this import.
pub fn stage(repository: &Path, scope: &MetadataScope) -> Result<ImportedHistory> {
    let inspect = || -> std::result::Result<_, Box<dyn std::error::Error>> {
        for (directory, expected) in [
            ("op_store", SimpleOpStore::NAME),
            ("op_heads", SimpleOpHeadsStore::NAME),
        ] {
            let marker = fs::read_to_string(repository.join(directory).join("type"))?;
            if marker.trim() != expected {
                return Err(format!("Unsupported legacy {directory} type: {marker:?}").into());
            }
        }

        let mut objects = Vec::new();
        let mut roots = BTreeSet::new();
        let mut operation_ids = BTreeSet::from([vec![0; 64]]);
        for (directory, kind) in [("views", "view"), ("operations", "operation")] {
            for entry in fs::read_dir(repository.join("op_store").join(directory))? {
                let entry = entry?;
                // Content-addressed temporary files are not published objects.
                let Some(id) = object_id(&entry.file_name().to_string_lossy()) else {
                    continue;
                };
                if !entry.file_type()?.is_file() {
                    return Err(format!(
                        "History object is not a regular file: {:?}",
                        entry.path()
                    )
                    .into());
                }
                let bytes = fs::read(entry.path())?;
                let touched = entry
                    .metadata()?
                    .modified()?
                    .duration_since(UNIX_EPOCH)?
                    .as_nanos();
                if kind == "view" {
                    let view = view_from_proto(proto::View::decode(bytes.as_slice())?)?;
                    roots.extend(
                        crate::view::View::new(view, false)
                            .all_referenced_commit_ids()
                            .cloned(),
                    );
                } else {
                    let operation =
                        operation_from_proto(proto::Operation::decode(bytes.as_slice())?)?;
                    if let Some(predecessors) = operation.commit_predecessors {
                        for (commit, previous) in predecessors {
                            roots.insert(commit);
                            roots.extend(previous);
                        }
                    }
                    operation_ids.insert(id.clone());
                }
                objects.push(HistoryObject {
                    kind,
                    id,
                    bytes,
                    touched,
                });
            }
        }

        let mut heads = Vec::new();
        for entry in fs::read_dir(repository.join("op_heads/heads"))? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "lock" {
                continue;
            }
            let name = name.to_str().ok_or("Non-UTF8 operation head name")?;
            let Some(id) = object_id(name) else {
                // Match the legacy loader's ignored non-hex temporary files,
                // but reject truncated hex IDs that it would treat as heads.
                if crate::hex_util::decode_hex(name).is_some() {
                    return Err(format!("Invalid operation head ID: {name}").into());
                }
                continue;
            };
            if !entry.file_type()?.is_file() || !operation_ids.contains(&id) {
                return Err(
                    format!("Operation head has no regular operation object: {name}").into(),
                );
            }
            heads.push(OperationId::new(id));
        }
        if heads.is_empty() {
            return Err("Legacy repository has no operation heads".into());
        }
        heads.sort();
        Ok((objects, roots, heads))
    };
    let (objects, commit_roots, operation_heads) = inspect().map_err(|err| {
        MigrationError(format!(
            "Inspect operation history at {}: {err}",
            repository.display()
        ))
    })?;
    let object_count = objects.len();
    let stage = || -> std::result::Result<(), jj_local_util::metadata::MetadataError> {
        for object in objects {
            scope.insert_object(object.kind, &object.id, object.bytes)?;
            let mut touched_key = object.kind.as_bytes().to_vec();
            touched_key.extend_from_slice(&object.id);
            scope.set_record(
                "object-touched",
                &touched_key,
                Some(object.touched.to_le_bytes().to_vec()),
            )?;
        }
        for head in &operation_heads {
            scope.set_record("op-heads", head.as_bytes(), Some(Vec::new()))?;
        }
        Ok(())
    };
    stage().map_err(|err| MigrationError(format!("Stage operation history: {err}")))?;
    Ok(ImportedHistory {
        commit_roots,
        operation_heads,
        object_count,
    })
}

/// Inspects a complete owner operation archive after namespace import.
/// This does not publish or rewrite objects. The adoption coordinator must retain
/// these native roots before retiring the source owner, including disconnected
/// views and predecessor commits not reachable from the current operation heads.
pub fn inspect_managed(scope: &MetadataScope) -> Result<ImportedHistory> {
    let inspect = || -> std::result::Result<_, Box<dyn std::error::Error>> {
        if scope.workspace_id() != jj_local_util::metadata::ROOT {
            return Err("Operation archive requires a repository scope".into());
        }
        let mut roots = BTreeSet::new();
        let mut operation_ids = BTreeSet::from([vec![0; 64]]);
        let mut object_count = 0;
        for kind in ["view", "operation"] {
            for (id, bytes) in scope.objects(kind, b"")? {
                if id.len() != 64 {
                    return Err(format!("Invalid imported {kind} object ID").into());
                }
                if kind == "view" {
                    let view = view_from_proto(proto::View::decode(bytes.as_slice())?)?;
                    roots.extend(
                        crate::view::View::new(view, false)
                            .all_referenced_commit_ids()
                            .cloned(),
                    );
                } else {
                    let operation =
                        operation_from_proto(proto::Operation::decode(bytes.as_slice())?)?;
                    if let Some(predecessors) = operation.commit_predecessors {
                        for (commit, previous) in predecessors {
                            roots.insert(commit);
                            roots.extend(previous);
                        }
                    }
                    operation_ids.insert(id);
                }
                object_count += 1;
            }
        }
        let mut operation_heads = Vec::new();
        for id in scope.record_keys("op-heads", b"")? {
            if id.len() != 64 || !operation_ids.contains(&id) {
                return Err("Imported operation head has no operation object".into());
            }
            operation_heads.push(OperationId::new(id));
        }
        if operation_heads.is_empty() {
            operation_heads.push(OperationId::from_bytes(&[0; 64]));
        }
        operation_heads.sort();
        Ok(ImportedHistory {
            commit_roots: roots,
            operation_heads,
            object_count,
        })
    };
    inspect().map_err(|err| MigrationError(format!("Inspect owner operation history: {err}")))
}

fn object_id(name: &str) -> Option<Vec<u8>> {
    if name.len() != 128
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    crate::hex_util::decode_hex(name)
}

#[cfg(test)]
mod tests {
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;

    use super::*;
    use crate::managed_op_store::ManagedOpStore;
    use crate::op_store::OpStore as _;
    use crate::op_store::Operation;
    use crate::op_store::RootOperationData;
    use crate::op_store::View;
    use crate::simple_op_store::operation_to_proto;
    use crate::simple_op_store::view_to_proto;

    #[test]
    fn rejects_missing_heads_and_corrupt_objects_before_staging() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let root = directory.path();
        fs::create_dir_all(root.join("op_store/views"))?;
        fs::create_dir_all(root.join("op_store/operations"))?;
        fs::create_dir_all(root.join("op_heads/heads"))?;
        fs::write(root.join("op_store/type"), SimpleOpStore::NAME)?;
        fs::write(root.join("op_heads/type"), SimpleOpHeadsStore::NAME)?;
        let database = root.join("metadata.db");
        fs::File::create(&database)?;
        let metadata = MetadataStore::initialize(&database)?;
        let owner = metadata.session()?;
        owner.begin()?;
        let scope = owner.scope(ROOT, ROOT);
        let view_id = vec![1; 64];
        let view_path = root.join("op_store/views").join("01".repeat(64));
        fs::write(
            &view_path,
            view_to_proto(&View::make_root(CommitId::from_bytes(&[7; 20]))).encode_to_vec(),
        )?;
        assert!(
            stage(root, &scope)
                .err()
                .unwrap()
                .to_string()
                .contains("no operation heads")
        );
        fs::write(root.join("op_heads/heads").join("02".repeat(64)), "")?;
        assert!(
            stage(root, &scope)
                .err()
                .unwrap()
                .to_string()
                .contains("no regular operation object")
        );
        assert!(scope.object("view", &view_id)?.is_none());
        assert!(!owner.has_pending_changes());
        fs::remove_file(root.join("op_heads/heads").join("02".repeat(64)))?;
        fs::write(root.join("op_heads/heads").join("00".repeat(64)), "")?;
        fs::write(&view_path, [0xff])?;
        assert!(stage(root, &scope).is_err());
        assert!(!owner.has_pending_changes());
        assert_eq!(metadata.snapshot()?.generation(), 0);
        Ok(())
    }

    #[test]
    fn managed_inspection_rejects_incomplete_archive_without_mutation() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let database = directory.path().join("metadata.db");
        fs::File::create(&database)?;
        let metadata = MetadataStore::initialize(&database)?;
        let owner = metadata.session()?;
        let scope = owner.scope([1; 16], ROOT);
        let empty = inspect_managed(&scope)?;
        assert_eq!(empty.object_count, 0);
        assert!(empty.commit_roots.is_empty());
        assert_eq!(empty.operation_heads, [OperationId::from_bytes(&[0; 64])]);
        owner.begin()?;
        scope.set_record("op-heads", &[2; 64], Some(Vec::new()))?;
        owner.commit()?;
        let before = metadata.snapshot()?.export()?;
        assert!(inspect_managed(&scope).is_err());
        assert_eq!(metadata.snapshot()?.export()?, before);
        owner.begin()?;
        scope.set_record("op-heads", &[2; 64], None)?;
        scope.set_record("op-heads", &[0; 64], Some(Vec::new()))?;
        owner.commit()?;
        assert_eq!(inspect_managed(&scope)?.object_count, 0);
        owner.begin()?;
        scope.insert_object("view", &[3; 64], vec![0xff])?;
        owner.commit()?;
        let before = metadata.snapshot()?.export()?;
        assert!(inspect_managed(&scope).is_err());
        assert_eq!(metadata.snapshot()?.export()?, before);
        assert!(!owner.has_pending_changes());
        assert!(inspect_managed(&owner.scope([1; 16], [4; 16])).is_err());
        Ok(())
    }

    #[test]
    fn preserves_wire_bytes_ids_hidden_roots_and_legacy_root_parents() -> testutils::TestResult {
        pollster::block_on(async {
            let directory = testutils::new_temp_dir();
            let root = directory.path();
            fs::create_dir_all(root.join("op_store/views"))?;
            fs::create_dir_all(root.join("op_store/operations"))?;
            fs::create_dir_all(root.join("op_heads/heads"))?;
            fs::write(root.join("op_store/type"), SimpleOpStore::NAME)?;
            fs::write(root.join("op_heads/type"), SimpleOpHeadsStore::NAME)?;
            let hidden = CommitId::from_bytes(&[7; 20]);
            let previous = CommitId::from_bytes(&[8; 20]);
            let view_id = crate::op_store::ViewId::from_bytes(&[1; 64]);
            let operation_id = OperationId::from_bytes(&[2; 64]);
            let mut view_bytes = view_to_proto(&View::make_root(hidden.clone())).encode_to_vec();
            // Unknown field 1000: a decode/re-encode would silently discard it.
            view_bytes.extend_from_slice(&[0xc0, 0x3e, 0x01]);
            fs::write(root.join("op_store/views").join(view_id.hex()), &view_bytes)?;
            let mut operation = Operation::make_root(view_id.clone());
            operation.commit_predecessors = Some(std::collections::BTreeMap::from([(
                hidden.clone(),
                vec![previous.clone()],
            )]));
            let operation_bytes = operation_to_proto(&operation).encode_to_vec();
            let operation_path = root.join("op_store/operations").join(operation_id.hex());
            fs::write(&operation_path, &operation_bytes)?;
            fs::write(root.join("op_heads/heads").join(operation_id.hex()), "")?;
            // A disconnected view is still part of the preserved archive.
            let orphan = CommitId::from_bytes(&[9; 20]);
            fs::write(
                root.join("op_store/views").join("03".repeat(64)),
                view_to_proto(&View::make_root(orphan.clone())).encode_to_vec(),
            )?;
            let database = root.join("metadata.db");
            fs::File::create(&database)?;
            let metadata = MetadataStore::initialize(&database)?;
            let owner = metadata.session()?;
            owner.begin()?;
            let scope = owner.scope(ROOT, ROOT);
            let imported = stage(root, &scope)?;
            assert_eq!(
                imported.commit_roots,
                BTreeSet::from([hidden, previous, orphan])
            );
            let inspected = inspect_managed(&scope)?;
            assert_eq!(inspected.commit_roots, imported.commit_roots);
            assert_eq!(inspected.operation_heads, imported.operation_heads);
            assert_eq!(inspected.object_count, imported.object_count);
            assert_eq!(imported.object_count, 3);
            assert_eq!(
                imported.operation_heads,
                std::slice::from_ref(&operation_id)
            );
            assert!(
                metadata
                    .snapshot()?
                    .object(ROOT, "view", view_id.as_bytes())?
                    .is_none()
            );
            stage(root, &scope)?;
            owner.commit()?;
            assert_eq!(scope.object("view", view_id.as_bytes())?, Some(view_bytes));
            assert_eq!(
                scope.object("operation", operation_id.as_bytes())?,
                Some(operation_bytes)
            );
            let touched_key = [b"operation".as_slice(), operation_id.as_bytes()].concat();
            assert_eq!(
                scope.record("object-touched", &touched_key)?,
                Some(
                    fs::metadata(operation_path)?
                        .modified()?
                        .duration_since(UNIX_EPOCH)?
                        .as_nanos()
                        .to_le_bytes()
                        .to_vec()
                )
            );
            let managed = ManagedOpStore::new(
                scope,
                RootOperationData {
                    root_commit_id: CommitId::from_bytes(&[0; 20]),
                },
            );
            assert_eq!(
                managed.read_operation(&operation_id).await?.parents,
                [managed.root_operation_id().clone()]
            );
            assert_eq!(
                fs::read_to_string(root.join("op_store/type"))?,
                SimpleOpStore::NAME
            );
            Ok(())
        })
    }
}
