// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Root-owned, recoverable moves of module working directories.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::MetadataSession;
use serde::Deserialize;
use serde::Serialize;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MoveIntent {
    kind: MoveKind,
    version: u32,
    root: Vec<u8>,
    moves: Vec<DirectoryMove>,
}

#[derive(Deserialize, Serialize)]
enum MoveKind {
    #[serde(rename = "module-directory-moves")]
    ModuleDirectoryMoves,
    #[serde(rename = "module-store-retirement")]
    ModuleStoreRetirement,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DirectoryMove {
    source: Vec<u8>,
    destination: Vec<u8>,
    identity: [u8; 16],
}

/// The owner's filesystem coordinator, never an independent module transaction.
/// Dropping it leaves any durable preparation available for recovery.
pub struct ManagedFilesystem {
    root: PathBuf,
    owner: Arc<MetadataSession>,
    intent: Option<MoveIntent>,
    applied: bool,
    _lock: Arc<FileLock>,
}

impl ManagedFilesystem {
    /// Acquires the root repository lock before inspecting or moving module files.
    pub fn lock(root: &Path, owner: Arc<MetadataSession>) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        let lock = owner.lock_filesystem().map_err(io::Error::other)?;
        Ok(Self {
            root,
            owner,
            intent: None,
            applied: false,
            _lock: lock,
        })
    }

    /// Checkpoints all staged metadata and ordered directory moves.
    /// Paths are relative to the owning workspace. Ancestor destinations precede
    /// descendants; an earlier source may be reused after it has been vacated.
    /// Destination parents may be supplied by an earlier move. No move overwrites
    /// an existing directory.
    pub fn prepare_moves(&mut self, moves: &[(PathBuf, PathBuf)]) -> io::Result<()> {
        self.prepare(moves, MoveKind::ModuleDirectoryMoves)
    }

    /// Retires native stores below the owning repository, not a workspace root.
    /// The caller stages registry and scoped metadata removal before preparation.
    pub fn prepare_store_retirement(&mut self, moves: &[(PathBuf, PathBuf)]) -> io::Result<()> {
        for (source, destination) in moves {
            validate_retirement_path(source, destination)?;
        }
        self.prepare(moves, MoveKind::ModuleStoreRetirement)
    }

    /// Selects repository-relative recovery even when invoked from a linked workspace.
    pub fn is_store_retirement_pending(owner: &MetadataSession) -> io::Result<bool> {
        let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
            return Ok(false);
        };
        let value: serde_json::Value = serde_json::from_slice(&pending.intent)?;
        Ok(
            value.get("kind").and_then(serde_json::Value::as_str)
                == Some("module-store-retirement"),
        )
    }

    fn prepare(&mut self, moves: &[(PathBuf, PathBuf)], kind: MoveKind) -> io::Result<()> {
        if self.intent.is_some() {
            return Err(invalid("Filesystem operation already prepared"));
        }
        let prepared = prepare_directory_moves(&self.root, moves)?;
        let intent = MoveIntent {
            kind,
            version: 1,
            root: path_to_bytes(&self.root)
                .map_err(io::Error::other)?
                .to_vec(),
            moves: prepared,
        };
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&intent).map_err(io::Error::other)?)
            .map_err(io::Error::other)?;
        self.intent = Some(intent);
        Ok(())
    }

    /// Reopens a durable move preparation under the same repository lock.
    pub fn resume(&mut self) -> io::Result<bool> {
        if self.intent.is_some() {
            return Err(invalid("Filesystem operation already prepared"));
        }
        let Some(pending) = self.owner.pending_preparation().map_err(io::Error::other)? else {
            return Ok(false);
        };
        let intent: MoveIntent =
            serde_json::from_slice(&pending.intent).map_err(io::Error::other)?;
        if intent.version != 1
            || path_from_bytes(&intent.root).map_err(io::Error::other)? != self.root
        {
            return Err(invalid(
                "Filesystem preparation belongs to a different workspace or format",
            ));
        }
        // Parse and validate every path before restoring provisional metadata.
        validate_directory_moves(&self.root, &intent.moves)?;
        if matches!(intent.kind, MoveKind::ModuleStoreRetirement) {
            for movement in &intent.moves {
                validate_retirement_path(
                    path_from_bytes(&movement.source).map_err(io::Error::other)?,
                    path_from_bytes(&movement.destination).map_err(io::Error::other)?,
                )?;
            }
        }
        self.owner
            .resume_preparation(pending.token)
            .map_err(io::Error::other)?;
        self.intent = Some(intent);
        Ok(true)
    }

    /// Idempotently applies moves, preserving unexpected files and directories.
    /// The owner publishes metadata only after every move and directory sync succeeds.
    pub fn apply(&mut self) -> io::Result<()> {
        self.applied = false;
        let intent = self
            .intent
            .as_ref()
            .ok_or_else(|| invalid("Filesystem operation is not prepared"))?;
        apply_directory_moves(&self.root, &intent.moves)?;
        self.applied = true;
        Ok(())
    }

    /// Publishes once while still holding the root filesystem lock. A failed
    /// apply cannot publish; its durable preparation remains available to retry.
    pub fn publish(self) -> io::Result<i64> {
        if !self.applied {
            return Err(invalid("Filesystem operation has not completed"));
        }
        self.owner.commit().map_err(io::Error::other)
    }
}

fn validate_retirement_path(source: &Path, destination: &Path) -> io::Result<()> {
    if !source.starts_with("submodules")
        || source == Path::new("submodules")
        || source.starts_with("submodules/retired")
        || !destination
            .strip_prefix("submodules/retired")
            .is_ok_and(|suffix| suffix.components().count() == 1)
    {
        return Err(invalid("Invalid retired module storage path"));
    }
    Ok(())
}

pub(crate) fn prepare_directory_moves(
    root: &Path,
    moves: &[(PathBuf, PathBuf)],
) -> io::Result<Vec<DirectoryMove>> {
    let mut sources = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    let mut moved_sources = HashMap::new();
    let mut prepared = Vec::with_capacity(moves.len());
    for (source, destination) in moves {
        let from = resolve(root, source)?;
        let to = resolve(root, destination)?;
        validate_move_paths(&mut sources, &mut destinations, &from, &to)?;
        let identity = directory_identity(&from)?
            .ok_or_else(|| invalid("Module source directory is missing"))?;
        let initial_destination = directory_move_source(&to, &moved_sources);
        let initial_destination = resolve(root, initial_destination.strip_prefix(root).unwrap())?;
        if initial_destination.symlink_metadata().is_ok() && !sources.contains(&to) {
            return Err(invalid("Module destination already exists"));
        }
        if !initial_destination.parent().unwrap().is_dir() {
            return Err(invalid("Module destination parent is missing"));
        }
        moved_sources.insert(to, from);
        prepared.push(DirectoryMove {
            source: path_to_bytes(source).map_err(io::Error::other)?.to_vec(),
            destination: path_to_bytes(destination)
                .map_err(io::Error::other)?
                .to_vec(),
            identity,
        });
    }
    Ok(prepared)
}

pub(crate) fn validate_directory_moves(root: &Path, moves: &[DirectoryMove]) -> io::Result<()> {
    let mut sources = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    for movement in moves {
        let from = resolve(
            root,
            path_from_bytes(&movement.source).map_err(io::Error::other)?,
        )?;
        let to = resolve(
            root,
            path_from_bytes(&movement.destination).map_err(io::Error::other)?,
        )?;
        validate_move_paths(&mut sources, &mut destinations, &from, &to)?;
    }
    Ok(())
}

fn validate_move_paths(
    sources: &mut BTreeSet<PathBuf>,
    destinations: &mut BTreeSet<PathBuf>,
    source: &Path,
    destination: &Path,
) -> io::Result<()> {
    check_disjoint(sources, source)?;
    check_disjoint(destinations, source)?;
    if !sources.contains(destination) {
        check_disjoint(sources, destination)?;
    }
    if source.starts_with(destination)
        || destination.starts_with(source)
        || destinations
            .range(destination.to_owned()..)
            .next()
            .is_some_and(|next| next.starts_with(destination))
    {
        return Err(invalid("Overlapping or unordered module filesystem moves"));
    }
    sources.insert(source.to_owned());
    destinations.insert(destination.to_owned());
    Ok(())
}

pub(crate) fn directory_move_source(path: &Path, sources: &HashMap<PathBuf, PathBuf>) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            sources
                .get(ancestor)
                .map(|source| source.join(path.strip_prefix(ancestor).unwrap()))
        })
        .unwrap_or_else(|| path.to_owned())
}

pub(crate) fn directory_move_sources(
    root: &Path,
    moves: &[DirectoryMove],
) -> io::Result<HashMap<PathBuf, PathBuf>> {
    // These paths were validated when the move plan was created. Build one
    // lookup for all targets, without rescanning moves or restatting ancestors.
    moves
        .iter()
        .map(|movement| {
            Ok((
                root.join(path_from_bytes(&movement.destination).map_err(io::Error::other)?),
                root.join(path_from_bytes(&movement.source).map_err(io::Error::other)?),
            ))
        })
        .collect()
}

pub(crate) fn apply_directory_moves(root: &Path, moves: &[DirectoryMove]) -> io::Result<()> {
    let mut directories = BTreeSet::new();
    for movement in moves {
        let from = resolve(
            root,
            path_from_bytes(&movement.source).map_err(io::Error::other)?,
        )?;
        let to = resolve(
            root,
            path_from_bytes(&movement.destination).map_err(io::Error::other)?,
        )?;
        match (directory_identity(&from)?, directory_identity(&to)?) {
            (Some(identity), None) if identity == movement.identity => {
                rename_without_replace(&from, &to)?;
            }
            (source, Some(identity))
                if identity == movement.identity && source != Some(identity) => {}
            _ => {
                return Err(invalid(
                    "Module directories changed while an operation was interrupted; contents were preserved",
                ));
            }
        }
        directories.insert(from.parent().unwrap().to_owned());
        directories.insert(to.parent().unwrap().to_owned());
    }
    #[cfg(unix)]
    for directory in directories {
        fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

/// Resolves each original directory to its identity-checked current location
/// during a partially applied move plan, without changing any directory.
/// This observer is for independent moves such as metadata retirement, not
/// plans that reuse an earlier source as a later destination.
pub(crate) fn current_directory_moves(
    root: &Path,
    moves: &[DirectoryMove],
) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    validate_directory_moves(root, moves)?;
    let mut locations = Vec::new();
    for movement in moves {
        let from = resolve(root, path_from_bytes(&movement.source).map_err(io::Error::other)?)?;
        let to = resolve(root, path_from_bytes(&movement.destination).map_err(io::Error::other)?)?;
        let current = match (directory_identity(&from)?, directory_identity(&to)?) {
            (Some(identity), None) if identity == movement.identity => from.clone(),
            (source, Some(identity)) if identity == movement.identity && source != Some(identity) => to,
            _ => return Err(invalid("Interrupted module directory identity changed")),
        };
        locations.push((from, current));
    }
    Ok(locations)
}

fn resolve(root: &Path, path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid("Module filesystem path must be relative"));
    }
    let first = path.components().next().unwrap().as_os_str();
    if first == ".git"
        || first == ".jj"
        || (first == ".kk"
            && !path
                .strip_prefix(".kk/managed-cache")
                .is_ok_and(|suffix| !suffix.as_os_str().is_empty()))
    {
        return Err(invalid("Protected module filesystem path"));
    }
    let mut resolved = root.to_owned();
    for component in path.components() {
        resolved.push(component);
        if let Ok(metadata) = resolved.symlink_metadata() {
            if !metadata.is_dir() {
                return Err(invalid("Module filesystem path is not a directory"));
            }
        } else if resolved.try_exists()? {
            return Err(invalid("Module filesystem path is inaccessible"));
        }
    }
    Ok(resolved)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check_disjoint(paths: &BTreeSet<PathBuf>, path: &Path) -> io::Result<()> {
    if path.ancestors().any(|ancestor| paths.contains(ancestor))
        || paths
            .range(path.to_owned()..)
            .next()
            .is_some_and(|next| next.starts_with(path))
    {
        return Err(invalid("Overlapping module filesystem moves"));
    }
    Ok(())
}

fn directory_identity(path: &Path) -> io::Result<Option<[u8; 16]>> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => Ok(Some(
            FileIdentity::from_symlink_path(path)?.persistent_id()?,
        )),
        Ok(_) => Err(invalid("Module filesystem path is not a directory")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn rename_without_replace(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            source,
            rustix::fs::CWD,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }
    #[cfg(windows)]
    {
        fs::rename(source, destination)
    }
    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        windows
    )))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Atomic directory moves without replacement are unavailable",
        ))
    }
}

#[cfg(test)]
mod tests {
    use jj_local_util::metadata::MetadataStore;
    use jj_local_util::metadata::ROOT;

    use super::*;

    fn fixture() -> testutils::TestResult<(tempfile::TempDir, MetadataStore, Arc<MetadataSession>)>
    {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join(".kk/repo"))?;
        fs::create_dir_all(directory.path().join(".kk/managed-cache/unloaded"))?;
        let path = directory.path().join(".kk/repo/metadata.db");
        drop(fs::File::create(&path)?);
        let store = MetadataStore::initialize(&path)?;
        let owner = Arc::new(store.session()?);
        Ok((directory, store, owner))
    }

    #[test]
    fn store_retirement_recovers_moves_and_metadata_together() -> testutils::TestResult {
        let (directory, metadata, owner) = fixture()?;
        let repository = directory.path().join(".kk/repo");
        let source = PathBuf::from("submodules/objects/old");
        let destination = PathBuf::from("submodules/retired/old");
        fs::create_dir_all(repository.join(&source))?;
        fs::create_dir_all(repository.join("submodules/retired"))?;
        fs::write(repository.join(&source).join("object"), b"retained bytes")?;
        owner.begin()?;
        owner
            .scope([1; 16], [2; 16])
            .set_record("checkout", b"", Some(vec![1]))?;
        owner.commit()?;
        owner.begin()?;
        owner.remove_module([1; 16])?;
        let mut operation = ManagedFilesystem::lock(&repository, owner.clone())?;
        operation.prepare_store_retirement(&[(source.clone(), destination.clone())])?;
        operation.apply()?;
        drop(operation);
        drop(owner);
        assert_eq!(
            metadata
                .snapshot()?
                .record([1; 16], [2; 16], "checkout", b"")?,
            Some(vec![1])
        );

        let recovered = Arc::new(metadata.session()?);
        assert!(ManagedFilesystem::is_store_retirement_pending(&recovered)?);
        let mut wrong_root = ManagedFilesystem::lock(directory.path(), recovered.clone())?;
        assert!(wrong_root.resume().is_err());
        drop(wrong_root);
        let mut operation = ManagedFilesystem::lock(&repository, recovered)?;
        assert!(operation.resume()?);
        operation.apply()?;
        operation.publish()?;
        assert!(
            metadata
                .snapshot()?
                .record([1; 16], [2; 16], "checkout", b"")?
                .is_none()
        );
        assert_eq!(
            fs::read(repository.join(destination).join("object"))?,
            b"retained bytes"
        );
        assert!(!repository.join(source).exists());
        assert!(metadata.pending_preparation()?.is_none());
        Ok(())
    }

    #[test]
    fn interrupted_batch_resumes_64_moves_and_publishes_once() -> testutils::TestResult {
        let (directory, metadata, owner) = fixture()?;
        let root = directory.path();
        let mut moves = Vec::new();
        owner.begin()?;
        for index in 1..=64 {
            let source = PathBuf::from(format!("child-{index:02}"));
            let destination = PathBuf::from(format!(".kk/managed-cache/unloaded/child-{index:02}"));
            fs::create_dir(root.join(&source))?;
            fs::write(root.join(&source).join("file"), "original")?;
            owner
                .scope([index; 16], [1; 16])
                .set_record("loaded", b"", Some(vec![1]))?;
            moves.push((source, destination));
        }
        owner.commit()?;
        owner.begin()?;
        for index in 1..=64 {
            owner
                .scope([index; 16], [1; 16])
                .set_record("loaded", b"", Some(vec![0]))?;
        }
        let mut operation = ManagedFilesystem::lock(root, owner.clone())?;
        operation.prepare_moves(&moves)?;
        for (from, to) in &moves[..32] {
            fs::rename(root.join(from), root.join(to))?;
        }
        fs::write(
            root.join(&moves[0].1).join("file"),
            "local edit after interruption",
        )?;
        drop(operation);
        owner.abort();
        drop(owner);
        assert_eq!(metadata.snapshot()?.generation(), 1);
        let recovered = Arc::new(metadata.session()?);
        let mut operation = ManagedFilesystem::lock(root, recovered)?;
        assert!(operation.resume()?);
        operation.apply()?;
        operation.apply()?;
        assert_eq!(operation.publish()?, 2);
        assert!(metadata.pending_preparation()?.is_none());
        for (index, (from, to)) in moves.iter().enumerate() {
            assert!(!root.join(from).exists());
            assert!(root.join(to).join("file").is_file());
            assert_eq!(
                metadata
                    .snapshot()?
                    .record([(index + 1) as u8; 16], [1; 16], "loaded", b"")?,
                Some(vec![0])
            );
        }
        assert_eq!(
            fs::read_to_string(root.join(&moves[0].1).join("file"))?,
            "local edit after interruption"
        );
        Ok(())
    }

    #[test]
    fn recovery_preserves_replacement_source_and_existing_destination() -> testutils::TestResult {
        for replace_source in [true, false] {
            let (directory, metadata, owner) = fixture()?;
            let root = directory.path();
            fs::create_dir(root.join("child"))?;
            fs::write(root.join("child/file"), "original")?;
            owner.begin()?;
            owner
                .scope(ROOT, ROOT)
                .set_record("loaded", b"", Some(vec![0]))?;
            let mut operation = ManagedFilesystem::lock(root, owner.clone())?;
            operation
                .prepare_moves(&[("child".into(), ".kk/managed-cache/unloaded/child".into())])?;
            drop(operation);
            owner.abort();
            let unexpected = if replace_source {
                fs::rename(root.join("child"), root.join("saved"))?;
                root.join("child")
            } else {
                root.join(".kk/managed-cache/unloaded/child")
            };
            fs::create_dir(&unexpected)?;
            fs::write(unexpected.join("local"), "unrelated local contents")?;
            let recovered = Arc::new(metadata.session()?);
            let mut operation = ManagedFilesystem::lock(root, recovered)?;
            assert!(operation.resume()?);
            assert!(operation.apply().is_err());
            assert!(operation.publish().is_err());
            assert_eq!(
                fs::read_to_string(unexpected.join("local"))?,
                "unrelated local contents"
            );
            assert_eq!(metadata.snapshot()?.generation(), 0);
            assert!(metadata.pending_preparation()?.is_some());
            let original = if replace_source {
                root.join("saved/file")
            } else {
                root.join("child/file")
            };
            assert_eq!(fs::read_to_string(original)?, "original");
        }
        Ok(())
    }

    #[test]
    fn nested_destinations_recover_after_each_move() -> testutils::TestResult {
        for applied in 0..=2 {
            let (directory, metadata, owner) = fixture()?;
            let root = directory.path();
            fs::create_dir(root.join("parent-source"))?;
            fs::write(root.join("parent-source/file"), "parent contents")?;
            fs::create_dir(root.join("leaf-source"))?;
            fs::write(root.join("leaf-source/file"), "leaf contents")?;
            let moves = vec![
                (PathBuf::from("parent-source"), PathBuf::from("parent")),
                (PathBuf::from("leaf-source"), PathBuf::from("parent/nested")),
            ];
            owner.begin()?;
            owner
                .scope(ROOT, ROOT)
                .set_record("loaded", b"", Some(vec![1]))?;
            let mut operation = ManagedFilesystem::lock(root, owner.clone())?;
            operation.prepare_moves(&moves)?;
            for (source, destination) in moves.iter().take(applied) {
                fs::rename(root.join(source), root.join(destination))?;
            }
            drop(operation);
            owner.abort();
            let recovered = Arc::new(metadata.session()?);
            let mut operation = ManagedFilesystem::lock(root, recovered)?;
            assert!(operation.resume()?);
            operation.apply()?;
            operation.publish()?;
            assert_eq!(metadata.snapshot()?.generation(), 1);
            assert_eq!(
                fs::read_to_string(root.join("parent/file"))?,
                "parent contents"
            );
            assert_eq!(
                fs::read_to_string(root.join("parent/nested/file"))?,
                "leaf contents"
            );
            assert!(metadata.pending_preparation()?.is_none());
        }
        Ok(())
    }

    #[test]
    fn vacated_source_can_be_filled_and_recovered_after_each_move() -> testutils::TestResult {
        for applied in 0..=2 {
            let (directory, metadata, owner) = fixture()?;
            let root = directory.path();
            fs::create_dir(root.join("working"))?;
            fs::write(root.join("working/file"), "source A")?;
            fs::create_dir(root.join("cached-B"))?;
            fs::write(root.join("cached-B/file"), "source B")?;
            let moves = vec![
                (PathBuf::from("working"), PathBuf::from("cached-A")),
                (PathBuf::from("cached-B"), PathBuf::from("working")),
            ];
            owner.begin()?;
            owner
                .scope(ROOT, ROOT)
                .set_record("source", b"", Some(vec![2]))?;
            let mut operation = ManagedFilesystem::lock(root, owner.clone())?;
            operation.prepare_moves(&moves)?;
            for (source, destination) in moves.iter().take(applied) {
                fs::rename(root.join(source), root.join(destination))?;
            }
            drop(operation);
            owner.abort();
            let mut operation = ManagedFilesystem::lock(root, Arc::new(metadata.session()?))?;
            assert!(operation.resume()?);
            operation.apply()?;
            operation.publish()?;
            assert_eq!(metadata.snapshot()?.generation(), 1);
            assert_eq!(fs::read_to_string(root.join("working/file"))?, "source B");
            assert_eq!(fs::read_to_string(root.join("cached-A/file"))?, "source A");
            assert!(!root.join("cached-B").exists());
        }
        Ok(())
    }

    #[test]
    fn replacement_in_a_vacated_source_is_preserved() -> testutils::TestResult {
        let (directory, metadata, owner) = fixture()?;
        let root = directory.path();
        fs::create_dir(root.join("working"))?;
        fs::write(root.join("working/file"), "source A")?;
        fs::create_dir(root.join("cached-B"))?;
        fs::write(root.join("cached-B/file"), "source B")?;
        owner.begin()?;
        let mut operation = ManagedFilesystem::lock(root, owner.clone())?;
        operation.prepare_moves(&[
            ("working".into(), "cached-A".into()),
            ("cached-B".into(), "working".into()),
        ])?;
        fs::rename(root.join("working"), root.join("cached-A"))?;
        fs::create_dir(root.join("working"))?;
        fs::write(root.join("working/local"), "new user contents")?;
        drop(operation);
        owner.abort();
        let mut operation = ManagedFilesystem::lock(root, Arc::new(metadata.session()?))?;
        assert!(operation.resume()?);
        assert!(operation.apply().is_err());
        assert!(operation.publish().is_err());
        assert_eq!(metadata.snapshot()?.generation(), 0);
        assert_eq!(
            fs::read_to_string(root.join("working/local"))?,
            "new user contents"
        );
        assert_eq!(fs::read_to_string(root.join("cached-A/file"))?, "source A");
        assert_eq!(fs::read_to_string(root.join("cached-B/file"))?, "source B");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn nested_destination_cannot_follow_a_moved_symlink() -> testutils::TestResult {
        let (directory, metadata, owner) = fixture()?;
        let root = directory.path();
        fs::create_dir(root.join("parent-source"))?;
        fs::create_dir(root.join("leaf-source"))?;
        fs::create_dir(root.join("outside"))?;
        std::os::unix::fs::symlink(root.join("outside"), root.join("parent-source/link"))?;
        owner.begin()?;
        let mut operation = ManagedFilesystem::lock(root, owner)?;
        assert!(
            operation
                .prepare_moves(&[
                    ("parent-source".into(), "parent".into()),
                    ("leaf-source".into(), "parent/link/target".into()),
                ])
                .is_err()
        );
        assert!(metadata.pending_preparation()?.is_none());
        assert!(root.join("leaf-source").is_dir());
        assert!(!root.join("outside/target").exists());
        Ok(())
    }

    #[test]
    fn invalid_and_overlapping_paths_never_prepare_or_move_files() -> testutils::TestResult {
        for moves in [
            vec![(PathBuf::from("../outside"), PathBuf::from("target"))],
            vec![(".kk/repo".into(), "target".into())],
            vec![("child".into(), "child/nested".into())],
            vec![
                ("child/nested".into(), "target/nested".into()),
                ("child".into(), "target".into()),
            ],
            vec![
                ("child".into(), "target".into()),
                ("child/nested".into(), "other".into()),
            ],
        ] {
            let (directory, metadata, owner) = fixture()?;
            fs::create_dir_all(directory.path().join("child/nested"))?;
            owner.begin()?;
            let mut operation = ManagedFilesystem::lock(directory.path(), owner)?;
            assert!(operation.prepare_moves(&moves).is_err());
            assert!(metadata.pending_preparation()?.is_none());
            assert!(directory.path().join("child/nested").is_dir());
        }
        Ok(())
    }
}
