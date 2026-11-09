// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Logical workspace inventory from a frozen or archived source owner.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::normalize_path;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataExport;
use jj_local_util::metadata::ROOT;
use prost::Message as _;

use crate::backend::CommitId;
use crate::object_id::ObjectId as _;
use crate::op_store::OperationId;
use jj_local_working_copy::protos::local_working_copy::Checkout;
use jj_simple_stores::protos::simple_op_store as proto;
use crate::ref_name::WorkspaceNameBuf;
use crate::simple_op_store::operation_from_proto;
use crate::simple_op_store::view_from_proto;

/// The historical operation that defines one source workspace's saved native pin.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceCheckout {
    /// Original operation identity; it is not the source's current operation head.
    pub operation: OperationId,
    /// Original native commit, before snapshotting any dirty files.
    pub commit: CommitId,
}

/// A source workspace retains its own identity even when it becomes a module alias.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceWorkspace {
    /// Stable source workspace ID, independent of the human-readable name.
    pub id: Identity,
    /// Original name used by the source's operation views.
    pub name: WorkspaceNameBuf,
    /// Last registered location, resolved against the original source repository.
    pub path: Option<PathBuf>,
    /// Retained checkout, including for a workspace whose path was forgotten.
    pub checkout: Option<SourceCheckout>,
}

/// Inventories every registered source workspace, not only the invoking checkout.
/// Paths are resolved without filesystem access so destination recovery can use
/// the same inventory after source retirement. The coordinator must separately
/// lock and validate physical directories and their owner locators before moves.
pub fn workspaces(export: &MetadataExport, repository: &Path) -> io::Result<Vec<SourceWorkspace>> {
    let mut records = BTreeMap::new();
    for record in export.records.iter().filter(|record| record.module == ROOT) {
        if records
            .insert(
                (
                    record.workspace,
                    record.kind.as_str(),
                    record.key.as_slice(),
                ),
                record.value.as_slice(),
            )
            .is_some()
        {
            return Err(invalid("Duplicate source workspace record"));
        }
    }
    let mut objects = BTreeMap::new();
    for object in export.objects.iter().filter(|object| object.module == ROOT) {
        if objects
            .insert(
                (object.kind.as_str(), object.key.as_slice()),
                object.value.as_slice(),
            )
            .is_some()
        {
            return Err(invalid("Duplicate source repository object"));
        }
    }
    let mut result = BTreeMap::new();
    for ((workspace, kind, key), value) in &records {
        if *workspace != ROOT || *kind != "workspace-names" {
            continue;
        }
        let id: Identity = (*key)
            .try_into()
            .map_err(|_| invalid("Invalid source workspace ID"))?;
        let name = std::str::from_utf8(value).map_err(io::Error::other)?;
        if id == ROOT
            || name.is_empty()
            || records
                .get(&(ROOT, "workspace-identities", name.as_bytes()))
                .copied()
                != Some(id.as_slice())
        {
            return Err(invalid("Inconsistent source workspace identity"));
        }
        let path = records
            .get(&(ROOT, "workspace-paths", name.as_bytes()))
            .map(|bytes| {
                Ok::<_, io::Error>(normalize_path(
                    &repository.join(path_from_bytes(bytes).map_err(io::Error::other)?),
                ))
            })
            .transpose()?;
        let name: WorkspaceNameBuf = name.to_owned().into();
        let checkout = records
            .get(&(id, "checkout", b"".as_slice()))
            .map(|bytes| -> io::Result<_> {
                let checkout = Checkout::decode(*bytes).map_err(io::Error::other)?;
                if checkout.workspace_name != name.as_str() || checkout.operation_id.len() != 64 {
                    return Err(invalid(
                        "Source checkout identity disagrees with workspace registry",
                    ));
                }
                let bytes = objects
                    .get(&("operation", checkout.operation_id.as_slice()))
                    .ok_or_else(|| invalid("Source checkout operation is missing"))?;
                let operation = operation_from_proto(
                    proto::Operation::decode(*bytes).map_err(io::Error::other)?,
                )
                .map_err(io::Error::other)?;
                let bytes = objects
                    .get(&("view", operation.view_id.as_bytes()))
                    .ok_or_else(|| invalid("Source checkout view is missing"))?;
                let view = view_from_proto(proto::View::decode(*bytes).map_err(io::Error::other)?)
                    .map_err(io::Error::other)?;
                let commit = view
                    .wc_commit_ids
                    .get(&name)
                    .ok_or_else(|| invalid("Source checkout view has no workspace pin"))?
                    .clone();
                Ok(SourceCheckout {
                    operation: OperationId::new(checkout.operation_id),
                    commit,
                })
            })
            .transpose()?;
        if path.is_some() && checkout.is_none() {
            return Err(invalid("Registered source workspace has no checkout"));
        }
        result.insert(
            id,
            SourceWorkspace {
                id,
                name,
                path,
                checkout,
            },
        );
    }
    for ((workspace, kind, key), value) in &records {
        if *workspace != ROOT {
            continue;
        }
        match *kind {
            "workspace-identities" => {
                let id: Identity = (*value)
                    .try_into()
                    .map_err(|_| invalid("Invalid source workspace ID"))?;
                if result
                    .get(&id)
                    .is_none_or(|entry| entry.name.as_str().as_bytes() != *key)
                {
                    return Err(invalid("Unpaired source workspace identity"));
                }
            }
            "workspace-paths" => {
                if !records.contains_key(&(ROOT, "workspace-identities", *key)) {
                    return Err(invalid("Unregistered source workspace path"));
                }
            }
            _ => {}
        }
    }
    Ok(result.into_values().collect())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use jj_local_util::metadata::MetadataStore;

    use super::*;
    use crate::managed_op_store::ManagedOpHeadsStore;
    use crate::managed_op_store::ManagedOpStore;
    use crate::managed_workspace_store::ManagedWorkspaceStore;
    use crate::op_heads_store::OpHeadsStore as _;
    use crate::op_store::OpStore as _;
    use crate::op_store::Operation;
    use crate::op_store::RootOperationData;
    use crate::op_store::View;
    use crate::workspace_store::WorkspaceStore as _;

    fn fixture() -> testutils::TestResult<(MetadataExport, PathBuf)> {
        pollster::block_on(async {
            let directory = testutils::new_temp_dir();
            let repository = directory.path().to_owned();
            let path = repository.join("metadata.db");
            std::fs::File::create(&path)?;
            let database = MetadataStore::initialize(&path)?;
            let owner = database.session()?;
            owner.begin()?;
            let scope = owner.scope(ROOT, ROOT);
            let names = ManagedWorkspaceStore::new(repository.clone(), scope.clone());
            let heads = ManagedOpHeadsStore::new(scope.clone());
            let root_commit = CommitId::from_bytes(&[0; 20]);
            let operations = ManagedOpStore::new(
                scope.clone(),
                RootOperationData {
                    root_commit_id: root_commit.clone(),
                },
            );
            for (name, id, pin) in [
                ("default", [1; 16], [11; 20]),
                ("alias", [2; 16], [12; 20]),
                ("forgotten", [3; 16], [13; 20]),
            ] {
                let name: WorkspaceNameBuf = name.into();
                names.ensure_workspace_id(&name, Some(id))?;
                names.add(&name, &repository.join("../workspaces").join(name.as_str()))?;
                let mut view = View::make_root(root_commit.clone());
                view.wc_commit_ids
                    .insert(name.clone(), CommitId::from_bytes(&pin));
                let view_id = operations.write_view(&view).await?;
                let mut operation = Operation::make_root(view_id);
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
                if name.as_str() == "forgotten" {
                    names.forget_paths(&[&name])?;
                }
                // The current head deliberately belongs to a different workspace
                // than the earlier saved checkouts. Inventory must use each WC's op.
                heads
                    .update_op_heads(&heads.get_op_heads().await?, &operation_id)
                    .await?;
            }
            owner.commit()?;
            Ok((database.snapshot()?.export()?, repository))
        })
    }

    #[test]
    fn preserves_alias_ids_paths_and_each_historical_pin_without_filesystem()
    -> testutils::TestResult {
        let (export, repository) = fixture()?;
        assert!(!repository.exists());
        let entries = workspaces(&export, &repository)?;
        assert_eq!(entries.len(), 3);
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(entry.id, [index as u8 + 1; 16]);
            assert_eq!(
                entry.checkout.as_ref().unwrap().commit,
                CommitId::from_bytes(&[index as u8 + 11; 20])
            );
        }
        assert_eq!(
            entries[0].path,
            Some(normalize_path(&repository.join("../workspaces/default")))
        );
        assert_eq!(
            entries[1].path,
            Some(normalize_path(&repository.join("../workspaces/alias")))
        );
        assert_eq!(entries[2].path, None);
        Ok(())
    }

    #[test]
    fn rejects_inconsistent_registry_and_missing_checkout_history() -> testutils::TestResult {
        let (export, repository) = fixture()?;
        let mut broken = export.clone();
        broken.records.retain(|record| {
            !(record.module == ROOT
                && record.workspace == ROOT
                && record.kind == "workspace-names"
                && record.key == [2; 16])
        });
        assert!(workspaces(&broken, &repository).is_err());
        let mut broken = export.clone();
        broken.objects.retain(|object| object.kind != "operation");
        assert!(workspaces(&broken, &repository).is_err());
        let mut broken = export.clone();
        broken.records.retain(|record| {
            !(record.module == ROOT && record.workspace == [1; 16] && record.kind == "checkout")
        });
        assert!(workspaces(&broken, &repository).is_err());
        let mut broken = export.clone();
        let checkout = broken
            .records
            .iter_mut()
            .find(|record| record.workspace == [1; 16] && record.kind == "checkout")
            .unwrap();
        let mut data = Checkout::decode(checkout.value.as_slice())?;
        data.workspace_name = "alias".to_owned();
        checkout.value = data.encode_to_vec();
        assert!(workspaces(&broken, &repository).is_err());
        Ok(())
    }
}
