// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Workspace-local mutable submodule records, independent of Git commit IDs.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::btree_map;
use std::fs;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;

use jj_local_util::metadata::MetadataScope;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension as _;
use serde::Deserialize;
use serde::Serialize;

use super::SubmoduleError;
use super::SubmoduleState;
use super::SubmoduleStates;
use crate::workspace::workspace_metadata_dir;

const MARKER: &[u8] = b"! kk submodule state is stored in submodules.db (format 1)\n";

/// A path map that records mutations so saving does not scan unchanged modules.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct SubmoduleStateMap {
    entries: BTreeMap<String, SubmoduleState>,
    #[serde(skip)]
    dirty: RefCell<BTreeSet<String>>,
}

impl Deref for SubmoduleStateMap {
    type Target = BTreeMap<String, SubmoduleState>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl SubmoduleStateMap {
    /// Inserts a record, retaining its persistent identity across pin updates.
    pub fn insert(&mut self, path: String, state: SubmoduleState) -> Option<SubmoduleState> {
        if self.entries.get(&path) != Some(&state) {
            self.dirty.get_mut().insert(path.clone());
        }
        self.entries.insert(path, state)
    }

    /// Removes the record at a placement path.
    pub fn remove(&mut self, path: &str) -> Option<SubmoduleState> {
        let removed = self.entries.remove(path);
        if removed.is_some() {
            self.dirty.get_mut().insert(path.to_owned());
        }
        removed
    }

    /// Mutates one record and tracks only an actual change.
    pub fn get_mut(&mut self, path: &str) -> Option<SubmoduleStateMut<'_>> {
        let value = self.entries.get_mut(path)?;
        Some(SubmoduleStateMut::new(path, value, &self.dirty))
    }
}

/// A mutation guard which leaves unchanged records clean.
pub struct SubmoduleStateMut<'a> {
    path: String,
    previous: SubmoduleState,
    value: &'a mut SubmoduleState,
    dirty: &'a RefCell<BTreeSet<String>>,
}

impl<'a> SubmoduleStateMut<'a> {
    fn new(
        path: &str,
        value: &'a mut SubmoduleState,
        dirty: &'a RefCell<BTreeSet<String>>,
    ) -> Self {
        Self {
            path: path.to_owned(),
            previous: value.clone(),
            value,
            dirty,
        }
    }
}

impl Deref for SubmoduleStateMut<'_> {
    type Target = SubmoduleState;

    fn deref(&self) -> &Self::Target {
        self.value
    }
}

impl DerefMut for SubmoduleStateMut<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value
    }
}

impl Drop for SubmoduleStateMut<'_> {
    fn drop(&mut self) {
        if self.previous != *self.value {
            self.dirty.borrow_mut().insert(self.path.clone());
        }
    }
}

impl<'a> IntoIterator for &'a SubmoduleStateMap {
    type Item = (&'a String, &'a SubmoduleState);
    type IntoIter = btree_map::Iter<'a, String, SubmoduleState>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

/// Tracks modifications made while visiting the existing placements.
pub struct SubmoduleStateIterMut<'a> {
    entries: btree_map::IterMut<'a, String, SubmoduleState>,
    dirty: &'a RefCell<BTreeSet<String>>,
}

impl<'a> Iterator for SubmoduleStateIterMut<'a> {
    type Item = (&'a String, SubmoduleStateMut<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        self.entries
            .next()
            .map(|(path, value)| (path, SubmoduleStateMut::new(path, value, self.dirty)))
    }
}

impl<'a> IntoIterator for &'a mut SubmoduleStateMap {
    type Item = (&'a String, SubmoduleStateMut<'a>);
    type IntoIter = SubmoduleStateIterMut<'a>;

    fn into_iter(self) -> Self::IntoIter {
        SubmoduleStateIterMut {
            entries: self.entries.iter_mut(),
            dirty: &self.dirty,
        }
    }
}

fn error(err: impl std::fmt::Display) -> SubmoduleError {
    SubmoduleError(format!("Submodule state database: {err}"))
}

pub(super) fn load_managed(scope: &MetadataScope) -> Result<SubmoduleStates, SubmoduleError> {
    let mut entries = BTreeMap::new();
    for (key, value) in scope.records("module-status", b"").map_err(error)? {
        let path = String::from_utf8(key).map_err(error)?;
        super::validate_path(&path)?;
        entries.insert(path, serde_json::from_slice(&value).map_err(error)?);
    }
    Ok(SubmoduleStates {
        storage_id: Some(crate::hex_util::encode_hex(&scope.workspace_id())),
        modules: SubmoduleStateMap {
            entries,
            dirty: RefCell::default(),
        },
    })
}

pub(super) fn save_managed(
    states: &SubmoduleStates,
    scope: &MetadataScope,
) -> Result<(), SubmoduleError> {
    let storage_id = crate::hex_util::encode_hex(&scope.workspace_id());
    if states
        .storage_id
        .as_ref()
        .is_some_and(|id| id != &storage_id)
    {
        return Err(error("owner workspace identity mismatch"));
    }
    for path in states.modules.dirty.borrow().iter() {
        super::validate_path(path)?;
        let value = states
            .modules
            .entries
            .get(path)
            .map(serde_json::to_vec)
            .transpose()
            .map_err(error)?;
        scope
            .set_record("module-status", path.as_bytes(), value)
            .map_err(error)?;
    }
    // The owner has only staged these writes. Keep dirty paths until the caller
    // drops/reloads this state after publication; abort must remain retryable.
    Ok(())
}

fn open(path: &Path, write: bool) -> Result<Connection, SubmoduleError> {
    let connection = Connection::open_with_flags(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )
    .map_err(error)?;
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(error)?;
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(error)?;
    if version != 1 {
        return Err(error("unsupported format version"));
    }
    Ok(connection)
}

pub(super) fn load(root: &Path) -> Result<SubmoduleStates, SubmoduleError> {
    let directory = workspace_metadata_dir(root).join("working_copy");
    let database = directory.join("submodules.db");
    match fs::read(directory.join("submodules.toml")) {
        Ok(bytes) if bytes == MARKER => {}
        Ok(bytes) => {
            let text = std::str::from_utf8(&bytes).map_err(error)?;
            return toml_edit::de::from_str(text).map_err(error);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SubmoduleStates::default());
        }
        Err(err) => return Err(err.into()),
    }
    let mut connection = open(&database, directory.join("submodules.db-journal").exists())?;
    let transaction = connection.transaction().map_err(error)?;
    let storage_id = transaction
        .query_row("SELECT storage_id FROM owner WHERE id=1", [], |row| {
            row.get(0)
        })
        .map_err(error)?;
    let mut statement = transaction
        .prepare("SELECT p.path,m.url,m.checkout,m.recorded,m.observed_change FROM placements p JOIN modules m ON m.id=p.module_id")
        .map_err(error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                SubmoduleState {
                    url: row.get(1)?,
                    checkout: row.get(2)?,
                    recorded: row.get(3)?,
                    observed_change: row.get(4)?,
                },
            ))
        })
        .map_err(error)?;
    let mut entries = BTreeMap::new();
    for row in rows {
        let (path, state) = row.map_err(error)?;
        super::validate_path(&path)?;
        entries.insert(path, state);
    }
    Ok(SubmoduleStates {
        storage_id,
        modules: SubmoduleStateMap {
            entries,
            dirty: RefCell::default(),
        },
    })
}

pub(super) fn save(states: &SubmoduleStates, root: &Path) -> Result<(), SubmoduleError> {
    let directory = workspace_metadata_dir(root).join("working_copy");
    let path = directory.join("submodules.db");
    let marker = directory.join("submodules.toml");
    let active = match fs::read(&marker) {
        Ok(bytes) => bytes == MARKER,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if path.try_exists()? {
        let mut connection = open(&path, true)?;
        write(&mut connection, states, !active)?;
    } else {
        let temporary = tempfile::NamedTempFile::new_in(&directory)?;
        let mut connection = Connection::open(temporary.path()).map_err(error)?;
        connection.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            CREATE TABLE owner(id INTEGER PRIMARY KEY CHECK(id=1), storage_id TEXT);
            CREATE TABLE modules(id BLOB PRIMARY KEY, url TEXT NOT NULL, checkout TEXT, recorded TEXT, observed_change TEXT);
            CREATE TABLE placements(path TEXT PRIMARY KEY, module_id BLOB NOT NULL UNIQUE REFERENCES modules(id));
            PRAGMA user_version=1;").map_err(error)?;
        write(&mut connection, states, true)?;
        drop(connection);
        temporary.persist(&path).map_err(|err| err.error)?;
    }
    // Make older binaries reject the new authoritative state rather than silently
    // loading a stale legacy table. Interrupted migration is completed on retry.
    if !active {
        super::write_atomic(&marker, MARKER)?;
    }
    states.modules.dirty.borrow_mut().clear();
    Ok(())
}

fn write(
    connection: &mut Connection,
    states: &SubmoduleStates,
    initial: bool,
) -> Result<(), SubmoduleError> {
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(error)?;
    let transaction = connection.transaction().map_err(error)?;
    if initial {
        transaction
            .execute("DELETE FROM placements", [])
            .map_err(error)?;
        transaction
            .execute("DELETE FROM modules", [])
            .map_err(error)?;
    }
    transaction.execute("INSERT INTO owner VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET storage_id=excluded.storage_id WHERE storage_id IS NOT excluded.storage_id", [&states.storage_id]).map_err(error)?;
    {
        let mut lookup = transaction
            .prepare("SELECT module_id FROM placements WHERE path=?1")
            .map_err(error)?;
        let mut insert = transaction.prepare("INSERT INTO modules VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET url=excluded.url,checkout=excluded.checkout,recorded=excluded.recorded,observed_change=excluded.observed_change WHERE url IS NOT excluded.url OR checkout IS NOT excluded.checkout OR recorded IS NOT excluded.recorded OR observed_change IS NOT excluded.observed_change").map_err(error)?;
        let mut place = transaction
            .prepare("INSERT INTO placements VALUES(?1,?2)")
            .map_err(error)?;
        let mut unplace = transaction
            .prepare("DELETE FROM placements WHERE path=?1")
            .map_err(error)?;
        let mut delete = transaction
            .prepare("DELETE FROM modules WHERE id=?1")
            .map_err(error)?;
        let dirty = states.modules.dirty.borrow();
        let paths: Box<dyn Iterator<Item = &String> + '_> = if initial {
            Box::new(states.modules.entries.keys())
        } else {
            Box::new(dirty.iter())
        };
        for path in paths {
            let previous: Option<Vec<u8>> = lookup
                .query_row([path], |row| row.get(0))
                .optional()
                .map_err(error)?;
            if let Some(state) = states.modules.get(path) {
                let new_placement = previous.is_none();
                let identity = previous.unwrap_or_else(|| rand::random::<[u8; 16]>().to_vec());
                insert
                    .execute(rusqlite::params![
                        identity,
                        state.url,
                        state.checkout,
                        state.recorded,
                        state.observed_change
                    ])
                    .map_err(error)?;
                if new_placement {
                    place
                        .execute(rusqlite::params![path, identity])
                        .map_err(error)?;
                }
            } else if let Some(identity) = previous {
                unplace.execute([path]).map_err(error)?;
                delete.execute([identity]).map_err(error)?;
            }
        }
    }

    transaction.commit().map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(commit: &str) -> SubmoduleState {
        SubmoduleState {
            url: "remote".into(),
            checkout: Some(commit.into()),
            recorded: Some(commit.into()),
            observed_change: Some("change".into()),
        }
    }

    #[test]
    fn managed_records_stage_only_dirty_rows_and_survive_aborted_preparation()
    -> testutils::TestResult {
        use jj_local_util::metadata::MetadataStore;
        use jj_local_util::metadata::ROOT;

        let file = tempfile::NamedTempFile::new()?;
        let metadata = MetadataStore::initialize(file.path())?;
        let owner = metadata.session()?;
        let scope = owner.scope(ROOT, [1; 16]);
        let mut states = load_managed(&scope)?;
        for index in 0..1000 {
            states
                .modules
                .insert(format!("module-{index:04}"), record("old"));
        }
        owner.begin()?;
        save_managed(&states, &scope)?;
        assert!(
            metadata
                .snapshot()?
                .record(ROOT, [1; 16], "module-status", b"module-0000")?
                .is_none()
        );
        owner.commit()?;
        let connection = Connection::open(file.path())?;
        connection.execute_batch(
            "CREATE TABLE changed_rows(key BLOB);
             CREATE TRIGGER count_updates AFTER UPDATE ON metadata_records
             WHEN new.kind='module-status' BEGIN INSERT INTO changed_rows VALUES(new.key); END;
             CREATE TRIGGER count_deletes AFTER DELETE ON metadata_records
             WHEN old.kind='module-status' BEGIN INSERT INTO changed_rows VALUES(old.key); END;",
        )?;
        let mut changed = load_managed(&scope)?;
        changed.modules.get_mut("module-0000").unwrap().checkout = Some("new".into());
        changed.modules.remove("module-0001");
        owner.begin()?;
        save_managed(&changed, &scope)?;
        owner.abort();
        assert_eq!(load_managed(&scope)?.modules.len(), 1000);
        owner.begin()?;
        save_managed(&changed, &scope)?;
        save_managed(&changed, &scope)?;
        owner.commit()?;
        let updated = load_managed(&scope)?;
        assert_eq!(updated.modules.len(), 999);
        assert_eq!(
            updated.modules["module-0000"].checkout.as_deref(),
            Some("new")
        );
        assert_eq!(
            connection.query_row("SELECT count(*) FROM changed_rows", [], |row| row
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn legacy_migration_stable_ids_and_incremental_updates() -> testutils::TestResult {
        let root = tempfile::tempdir()?;
        let directory = root.path().join(".kk/working_copy");
        fs::create_dir_all(&directory)?;
        let mut original = SubmoduleStates::default();
        original.storage_id = Some("owner".into());
        for index in 0..1000 {
            original
                .modules
                .insert(format!("module-{index:04}"), record("old"));
        }
        let legacy = toml_edit::ser::to_string(&original)?;
        fs::write(directory.join("submodules.toml"), &legacy)?;
        let mut states = load(root.path())?;
        save(&states, root.path())?;
        assert_eq!(fs::read(directory.join("submodules.toml"))?, MARKER);
        assert!(toml_edit::de::from_str::<SubmoduleStates>(std::str::from_utf8(MARKER)?).is_err());
        let connection = open(&directory.join("submodules.db"), true)?;
        let identity: Vec<u8> = connection.query_row(
            "SELECT module_id FROM placements WHERE path='module-0001'",
            [],
            |row| row.get(0),
        )?;
        connection.execute_batch("CREATE TABLE edits(path TEXT); CREATE TRIGGER updated AFTER UPDATE ON modules BEGIN INSERT INTO edits SELECT path FROM placements WHERE module_id=new.id; END; CREATE TRIGGER placement_updated BEFORE UPDATE ON placements BEGIN SELECT RAISE(ABORT,'placement must remain unchanged'); END;")?;
        states.modules.get_mut("module-0001").unwrap().recorded = Some("new".into());
        for (_, state) in &mut states.modules {
            assert_eq!(state.url, "remote");
        }
        assert_eq!(states.modules.dirty.borrow().len(), 1);
        save(&states, root.path())?;
        assert_eq!(
            connection.query_row("SELECT count(*) FROM edits", [], |row| row.get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            connection.query_row(
                "SELECT module_id FROM placements WHERE path='module-0001'",
                [],
                |row| row.get::<_, Vec<u8>>(0)
            )?,
            identity
        );
        let reloaded = load(root.path())?;
        assert_eq!(
            reloaded.modules["module-0001"].recorded.as_deref(),
            Some("new")
        );
        assert_eq!(
            reloaded.modules["module-0002"].recorded.as_deref(),
            Some("old")
        );
        let before = fs::read(directory.join("submodules.db"))?;
        save(&states, root.path())?;
        assert_eq!(fs::read(directory.join("submodules.db"))?, before);
        // An interrupted first import does not publish the new database until
        // the marker is atomically replaced. Retry imports the legacy state.
        fs::write(directory.join("submodules.toml"), &legacy)?;
        let legacy_states = load(root.path())?;
        assert_eq!(
            legacy_states.modules["module-0001"].recorded.as_deref(),
            Some("old")
        );
        save(&legacy_states, root.path())?;
        assert_eq!(
            load(root.path())?.modules["module-0001"]
                .recorded
                .as_deref(),
            Some("old")
        );
        Ok(())
    }

    #[test]
    fn failed_transaction_retains_pending_changes_and_deletions() -> testutils::TestResult {
        let root = tempfile::tempdir()?;
        let directory = root.path().join(".kk/working_copy");
        fs::create_dir_all(&directory)?;
        let mut states = SubmoduleStates::default();
        states.modules.insert("a".into(), record("old"));
        states.modules.insert("b".into(), record("old"));
        save(&states, root.path())?;
        let connection = open(&directory.join("submodules.db"), true)?;
        connection.execute_batch("CREATE TRIGGER fail BEFORE UPDATE ON modules WHEN new.id=(SELECT module_id FROM placements WHERE path='b') BEGIN SELECT RAISE(ABORT,'test failure'); END;")?;
        states.modules.remove("a");
        states.modules.get_mut("b").unwrap().recorded = Some("new".into());
        assert!(save(&states, root.path()).is_err());
        let old = load(root.path())?;
        assert!(old.modules.contains_key("a"));
        assert_eq!(old.modules["b"].recorded.as_deref(), Some("old"));
        assert_eq!(states.modules.dirty.borrow().len(), 2);
        connection.execute_batch("DROP TRIGGER fail")?;
        save(&states, root.path())?;
        let updated = load(root.path())?;
        assert!(!updated.modules.contains_key("a"));
        assert_eq!(updated.modules["b"].recorded.as_deref(), Some("new"));
        connection.pragma_update(None, "user_version", 2)?;
        assert!(load(root.path()).is_err());
        assert!(save(&states, root.path()).is_err());
        Ok(())
    }
}
