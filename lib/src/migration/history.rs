// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! One-time removal of obsolete permanent discard records under maintenance lock.

use std::path::Path;

use jj_local_util::metadata::{Identity, MetadataStore, ROOT};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};

use super::{MigrationError, Result};
use crate::shallow::ShallowState;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Uses only a small layout marker; never reads the legacy history blob.
pub fn needs_upgrade(repository: &Path) -> Result<bool> {
    let inspect = || -> std::result::Result<bool, Error> {
        let path = repository.join("metadata.db");
        if !path.is_file()
            || std::fs::read_to_string(repository.join("store/type"))
                .ok()
                .as_deref()
                .map(str::trim)
                != Some(crate::git_backend::GitBackend::MANAGED_NAME)
        {
            return Ok(false);
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let pending: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata_preparation)",
            [],
            |row| row.get(0),
        )?;
        if pending {
            return Ok(false);
        }
        let marker: Option<Vec<u8>> = connection.query_row(
            "SELECT value FROM metadata_records WHERE module=?1 AND workspace=?1 AND kind='history' AND key=?2",
            rusqlite::params![ROOT.as_slice(), b"layout".as_slice()], |row| row.get(0),
        ).optional()?;
        match marker.as_deref() {
            None => Ok(true),
            Some(marker) if marker == jj_git_backend::history::HISTORY_FORMAT => Ok(false),
            Some(_) => Err("Unsupported history layout".into()),
        }
    };
    inspect().map_err(|err| MigrationError(format!("History layout: {err}")))
}

/// The caller holds the exclusive repository maintenance lock.
pub fn upgrade(repository: &Path) -> Result<()> {
    let migrate = || -> std::result::Result<(), Error> {
        let path = repository.join("metadata.db");
        let store = MetadataStore::load(&path, true)?;
        if store.pending_preparation()?.is_some() {
            return Err("Resume pending metadata maintenance before history migration".into());
        }
        if !needs_upgrade(repository)? {
            return Ok(());
        }
        let session = store.session()?;
        session.begin()?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut statement = connection.prepare(
            "SELECT module,workspace,value FROM metadata_records WHERE kind='history' AND key=?1",
        )?;
        let records = statement.query_map([b"state".as_slice()], |row| {
            Ok((
                row.get::<_, Identity>(0)?,
                row.get::<_, Identity>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in records {
            let (module, workspace, bytes) = row?;
            let state: ShallowState = serde_json::from_slice(&bytes)?;
            let canonical = serde_json::to_vec(&state)?;
            if canonical != bytes {
                session.scope(module, workspace).set_record(
                    "history",
                    b"state",
                    Some(canonical),
                )?;
            }
        }
        session.scope(ROOT, ROOT).set_record(
            "history",
            b"layout",
            Some(jj_git_backend::history::HISTORY_FORMAT.to_vec()),
        )?;
        session.commit()?;
        Ok(())
    };
    migrate().map_err(|err| MigrationError(format!("History layout migration: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, MetadataStore) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("store")).unwrap();
        std::fs::write(
            directory.path().join("store/type"),
            crate::git_backend::GitBackend::MANAGED_NAME,
        )
        .unwrap();
        std::fs::File::create(directory.path().join("metadata.db")).unwrap();
        let store = MetadataStore::initialize(&directory.path().join("metadata.db")).unwrap();
        (directory, store)
    }

    #[test]
    fn migrates_all_namespaces_once_and_preserves_graph() -> crate::tests::TestResult {
        let (directory, store) = fixture();
        let owner = store.session()?;
        owner.begin()?;
        let discarded = vec!["a".repeat(40); 4096];
        let graph = serde_json::json!({"version":2,"generation":7,"missing":{("b".repeat(40)):["c".repeat(40)]}});
        for (module, graph) in [(ROOT, serde_json::Value::Null), ([1; 16], graph.clone())] {
            owner.scope(module, ROOT).set_record(
                "history",
                b"state",
                Some(serde_json::to_vec(
                    &serde_json::json!({"discarded":discarded,"graph":graph}),
                )?),
            )?;
        }
        owner.scope([1; 16], [2; 16]).set_record(
            "history",
            b"state",
            Some(serde_json::to_vec(
                &serde_json::json!({"discarded": discarded,"graph": graph}),
            )?),
        )?;
        owner.commit()?;
        assert!(needs_upgrade(directory.path())?);
        upgrade(directory.path())?;
        assert!(!needs_upgrade(directory.path())?);
        let snapshot = store.snapshot()?;
        let root = snapshot.record(ROOT, ROOT, "history", b"state")?.unwrap();
        assert_eq!(root, b"{}");
        let child: serde_json::Value = serde_json::from_slice(
            &snapshot
                .record([1; 16], ROOT, "history", b"state")?
                .unwrap(),
        )?;
        assert_eq!(child, serde_json::json!({"graph":graph}));
        let scoped = snapshot
            .record([1; 16], [2; 16], "history", b"state")?
            .unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&scoped)?, child);
        let generation = snapshot.generation();
        upgrade(directory.path())?;
        assert_eq!(store.snapshot()?.generation(), generation);
        Ok(())
    }

    #[test]
    fn invalid_graph_rolls_back_entire_upgrade() -> crate::tests::TestResult {
        let (directory, store) = fixture();
        let owner = store.session()?;
        owner.begin()?;
        let original = br#"{"discarded":["obsolete"],"graph":null}"#.to_vec();
        owner
            .scope(ROOT, ROOT)
            .set_record("history", b"state", Some(original.clone()))?;
        owner.scope([1; 16], ROOT).set_record(
            "history",
            b"state",
            Some(br#"{"graph":{"version":99,"generation":0,"missing":{}}}"#.to_vec()),
        )?;
        owner.commit()?;
        assert!(upgrade(directory.path()).is_err());
        assert!(needs_upgrade(directory.path())?);
        assert_eq!(
            store.snapshot()?.record(ROOT, ROOT, "history", b"state")?,
            Some(original)
        );
        Ok(())
    }

    #[test]
    fn pending_preparation_is_not_rewritten() -> crate::tests::TestResult {
        let (directory, store) = fixture();
        let owner = store.session()?;
        owner.begin()?;
        owner.scope(ROOT, ROOT).set_record(
            "history",
            b"state",
            Some(br#"{"discarded":[]}"#.to_vec()),
        )?;
        let token = owner.prepare_filesystem(b"pending shallow recovery")?;
        assert!(!needs_upgrade(directory.path())?);
        assert!(upgrade(directory.path()).is_err());
        assert_eq!(store.pending_preparation()?.unwrap().token, token);
        Ok(())
    }
    #[test]
    fn unknown_layout_is_not_downgraded() -> crate::tests::TestResult {
        let (directory, store) = fixture();
        let owner = store.session()?;
        owner.begin()?;
        owner
            .scope(ROOT, ROOT)
            .set_record("history", b"layout", Some(b"future-v99".to_vec()))?;
        owner.commit()?;
        let generation = store.snapshot()?.generation();
        assert!(needs_upgrade(directory.path()).is_err());
        assert!(upgrade(directory.path()).is_err());
        assert_eq!(store.snapshot()?.generation(), generation);
        Ok(())
    }
}
