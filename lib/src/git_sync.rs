// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

//! Offline object and reference exchange with an independent Git repository.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use crate::backend::CommitId;

/// Local reference names and peeled commit targets.
pub type References = BTreeMap<String, String>;

/// Events emitted by offline Git synchronization; presentation belongs to the caller.
#[derive(Debug)]
pub enum ProgressEvent {
    /// A new synchronization phase has started.
    Stage(&'static str),
    /// Work completed within a phase.
    Progress {
        /// Human-readable name of this phase.
        phase: &'static str,
        /// Number processed so far.
        completed: usize,
        /// Total, if known.
        total: Option<usize>,
    },
    /// Unique commits and source references selected for this attempt.
    Selected {
        /// Number of selected commits.
        commits: usize,
        /// Number of selected branches or bookmarks.
        branches: usize,
        /// Number of selected tags.
        tags: usize,
    },
    /// Object transfer progress, including reuse at the destination.
    Objects {
        /// Number examined so far.
        processed: usize,
        /// Total number of selected objects.
        total: usize,
        /// Objects newly copied.
        copied: usize,
        /// Objects already present.
        reused: usize,
    },
    /// References successfully published.
    References {
        /// New references.
        created: usize,
        /// Existing references moved.
        updated: usize,
        /// References removed.
        deleted: usize,
    },
    /// A Git lock or operation is busy.
    Waiting(String),
    /// The previous wait finished and the enclosing phase continues.
    Resumed,
    /// Concurrent changes require another attempt.
    Retry(&'static str),
}

/// Fallible observer used by the CLI to report status without mixing it with data.
pub type Progress<'a> = dyn FnMut(ProgressEvent) -> Result<(), String> + 'a;

/// Executes Git without inherited repository overrides, hooks or network access.
pub fn git(
    path: &Path,
    args: &[&str],
    input: &[u8],
    progress: &mut Progress<'_>,
) -> Result<Vec<u8>, String> {
    git_os(
        path,
        &args.iter().map(OsStr::new).collect::<Vec<_>>(),
        input,
        progress,
    )
}

fn git_os(
    path: &Path,
    args: &[&OsStr],
    input: &[u8],
    progress: &mut Progress<'_>,
) -> Result<Vec<u8>, String> {
    let mut waiting = false;
    loop {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        let mut child = command
            .arg("--git-dir")
            .arg(path)
            .args([
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| err.to_string())?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input)
            .map_err(|err| err.to_string())?;
        let output = child.wait_with_output().map_err(|err| err.to_string())?;
        if output.status.success() {
            if waiting {
                progress(ProgressEvent::Resumed)?;
            }
            return Ok(output.stdout);
        }
        let message = String::from_utf8_lossy(&output.stderr).into_owned();
        if message.contains(".lock") && message.contains("File exists") {
            waiting = true;
            progress(ProgressEvent::Waiting(format!(
                "Git operation in {}",
                path.display()
            )))?;
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        if waiting {
            progress(ProgressEvent::Resumed)?;
        }
        return Err(message);
    }
}

/// Opens existing metadata unchanged, or initializes an independent non-bare Git repository.
/// Returns whether this call created the repository.
pub fn open_or_init(
    root: &Path,
    hash: gix::hash::Kind,
    progress: &mut Progress<'_>,
) -> Result<(gix::Repository, bool), String> {
    let path = root.join(".git");
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            return gix::open(&path)
                .map(|repo| (repo, false))
                .map_err(|err| err.to_string());
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.to_string()),
    }
    progress(ProgressEvent::Stage("Initializing ordinary Git repository"))?;
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return gix::open(&path)
                .map(|repo| (repo, false))
                .map_err(|err| err.to_string());
        }
        Err(err) => return Err(err.to_string()),
    }
    let format = format!("--object-format={hash}");
    git_os(
        &path,
        &[
            OsStr::new("--work-tree"),
            root.as_os_str(),
            OsStr::new("-c"),
            OsStr::new("core.bare=false"),
            OsStr::new("init"),
            OsStr::new("--quiet"),
            OsStr::new("--template="),
            OsStr::new(&format),
        ],
        b"",
        progress,
    )?;
    std::fs::create_dir_all(path.join("info")).map_err(|err| err.to_string())?;
    std::fs::write(path.join("info/exclude"), b"/.kk/\n/.jj/\n").map_err(|err| err.to_string())?;
    gix::open(&path)
        .map(|repo| (repo, true))
        .map_err(|err| err.to_string())
}

/// Reads local branches and tags, treating annotated tags as lightweight tags.
pub fn references(
    path: &Path,
    branches: bool,
    tags: bool,
    progress: &mut Progress<'_>,
) -> Result<References, String> {
    progress(ProgressEvent::Stage("Reading Git references"))?;
    wait_for_references(path, progress)?;
    let output = git(
        path,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
        b"",
        progress,
    )?;
    let mut refs = References::new();
    let listing = String::from_utf8_lossy(&output);
    let total = listing.lines().count();
    for (index, line) in listing.lines().enumerate() {
        let (id, name) = line
            .split_once(' ')
            .ok_or_else(|| "Invalid Git reference listing".to_owned())?;
        if branches && name.starts_with("refs/heads/") || tags && name.starts_with("refs/tags/") {
            let value = git(
                path,
                &["rev-parse", "--verify", &format!("{id}^{{commit}}")],
                b"",
                progress,
            )?;
            refs.insert(
                name.to_owned(),
                String::from_utf8_lossy(&value).trim().to_owned(),
            );
        }
        progress(ProgressEvent::Progress {
            phase: "Reading Git references",
            completed: index + 1,
            total: Some(total),
        })?;
    }
    Ok(refs)
}

/// Refuses unresolved index entries without touching the index or worktree.
pub fn check_index(path: &Path, progress: &mut Progress<'_>) -> Result<(), String> {
    progress(ProgressEvent::Stage("Checking Git index"))?;
    if !git(path, &["ls-files", "--unmerged"], b"", progress)?.is_empty() {
        return Err("Git index contains unresolved conflicts".to_owned());
    }
    Ok(())
}

/// Copies exact commits and their snapshot closure, without following parents.
pub fn copy_objects(
    source: &gix::Repository,
    destination: &gix::Repository,
    ids: &[String],
    progress: &mut Progress<'_>,
) -> Result<(), String> {
    use gix::objs::Write as _;
    if source.object_hash() != destination.object_hash() {
        return Err("Git and kk use different object hash algorithms".to_owned());
    }
    let mut objects = BTreeSet::new();
    let mut roots = Vec::new();
    progress(ProgressEvent::Stage("Resolving snapshot trees"))?;
    for (index, hex) in ids.iter().enumerate() {
        let id = gix::ObjectId::from_hex(hex.as_bytes()).map_err(|err| err.to_string())?;
        let commit = source.find_commit(id).map_err(|err| err.to_string())?;
        let tree = commit.tree_id().map_err(|err| err.to_string())?.detach();
        roots.push(tree);
        objects.insert(id);
        progress(ProgressEvent::Progress {
            phase: "Resolving snapshot trees",
            completed: index + 1,
            total: Some(ids.len()),
        })?;
    }
    objects.extend(snapshot_objects(source, roots, progress)?);
    progress(ProgressEvent::Stage("Copying Git objects"))?;
    let total = objects.len();
    let mut copied = 0;
    let mut reused = 0;
    progress(ProgressEvent::Objects {
        processed: 0,
        total,
        copied,
        reused,
    })?;
    for (index, id) in objects.into_iter().enumerate() {
        if destination
            .try_find_object(id)
            .map_err(|err| err.to_string())?
            .is_some()
        {
            reused += 1;
        } else {
            let object = source.find_object(id).map_err(|err| err.to_string())?;
            destination
                .objects
                .write_buf(object.kind, &object.data)
                .map_err(|err| err.to_string())?;
            copied += 1;
        }
        progress(ProgressEvent::Objects {
            processed: index + 1,
            total,
            copied,
            reused,
        })?;
    }
    Ok(())
}

fn snapshot_objects(
    source: &gix::Repository,
    roots: Vec<gix::ObjectId>,
    progress: &mut Progress<'_>,
) -> Result<BTreeSet<gix::ObjectId>, String> {
    progress(ProgressEvent::Stage("Scanning snapshot objects"))?;
    let objects = crate::git_backend::tree_objects_with_progress(source, roots, &mut |completed| {
        progress(ProgressEvent::Progress {
            phase: "Scanning snapshot objects",
            completed,
            total: None,
        })
        .map_err(|message| crate::backend::BackendError::Other(message.into()))
    })
    .map_err(|err| err.to_string())?;
    progress(ProgressEvent::Progress {
        phase: "Scanning snapshot objects",
        completed: objects.len(),
        total: Some(objects.len()),
    })?;
    Ok(objects)
}

/// Options governing reference publication.
#[derive(Clone, Copy, Default)]
pub struct Policy {
    /// Include local branches/bookmarks.
    pub branches: bool,
    /// Include tags.
    pub tags: bool,
    /// Allow non-fast-forward branch updates.
    pub force_branches: bool,
    /// Allow existing tags to move.
    pub force_tags: bool,
    /// Delete destination-only branches.
    pub delete_branches: bool,
    /// Delete destination-only tags.
    pub delete_tags: bool,
}

/// Computes a complete update, rejecting unauthorized overwrites before publication.
pub fn updates(
    source: &References,
    target: &References,
    policy: Policy,
    mut ancestor: impl FnMut(&str, &str, &mut Progress<'_>) -> Result<bool, String>,
    progress: &mut Progress<'_>,
) -> Result<BTreeMap<String, Option<String>>, String> {
    progress(ProgressEvent::Stage("Checking reference updates"))?;
    let mut updates = BTreeMap::new();
    let total = source.len() + target.len();
    let mut completed = 0;
    for (name, new) in source {
        if target.get(name) != Some(new) {
            if let Some(old) = target.get(name) {
                let allowed = if name.starts_with("refs/tags/") {
                    policy.force_tags
                } else {
                    policy.force_branches || ancestor(old, new, progress)?
                };
                if !allowed {
                    return Err(format!(
                        "Refusing to overwrite {name}; enable the corresponding force option"
                    ));
                }
            }
            updates.insert(name.clone(), Some(new.clone()));
        }
        completed += 1;
        progress(ProgressEvent::Progress {
            phase: "Checking reference updates",
            completed,
            total: Some(total),
        })?;
    }
    for name in target.keys() {
        completed += 1;
        progress(ProgressEvent::Progress {
            phase: "Checking reference updates",
            completed,
            total: Some(total),
        })?;
        let delete = if name.starts_with("refs/tags/") {
            policy.delete_tags
        } else {
            policy.delete_branches
        };
        if delete && !source.contains_key(name) {
            updates.insert(name.clone(), None);
        }
    }
    Ok(updates)
}

/// Parses a hexadecimal commit identity.
pub fn commit_id(hex: &str) -> Result<CommitId, String> {
    CommitId::try_from_hex(hex).ok_or_else(|| format!("Invalid commit ID: {hex}"))
}

/// Holds a Git-compatible exclusive-create lock without changing its protected file.
pub struct GitLock {
    path: std::path::PathBuf,
}

impl GitLock {
    /// Waits for an existing Git operation, then reserves the protected file.
    pub fn acquire(path: std::path::PathBuf, progress: &mut Progress<'_>) -> Result<Self, String> {
        let started = std::time::Instant::now();
        let mut waiting = false;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => {
                    let lock = Self { path };
                    if waiting {
                        progress(ProgressEvent::Resumed)?;
                    }
                    return Ok(lock);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if started.elapsed() >= std::time::Duration::from_secs(10) {
                        return Err(format!(
                            "Timed out waiting for {}. Check whether another Git operation holds this lock.",
                            path.display()
                        ));
                    }
                    waiting = true;
                    progress(ProgressEvent::Waiting(path.display().to_string()))?;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(err) => return Err(err.to_string()),
            }
        }
    }
}

impl Drop for GitLock {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.path));
    }
}

/// Recomputes exported commits' boundaries, preserving unrelated Git shallow entries.
pub fn update_boundaries(
    path: &Path,
    repository: &gix::Repository,
    ids: &[String],
    progress: &mut Progress<'_>,
) -> Result<(), String> {
    progress(ProgressEvent::Stage("Updating shallow boundaries"))?;
    let _lock = GitLock::acquire(path.join("shallow.lock"), progress)?;
    let mut boundaries = BTreeSet::new();
    match std::fs::read_to_string(path.join("shallow")) {
        Ok(value) => boundaries.extend(value.lines().map(str::to_owned)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.to_string()),
    }
    for hex in ids {
        let id = gix::ObjectId::from_hex(hex.as_bytes()).map_err(|err| err.to_string())?;
        let commit = repository.find_commit(id).map_err(|err| err.to_string())?;
        let mut missing_parent = false;
        for parent in commit.decode().map_err(|err| err.to_string())?.parents() {
            match repository
                .try_find_object(parent)
                .map_err(|err| err.to_string())?
            {
                Some(object) => {
                    object
                        .try_into_commit()
                        .map_err(|err| err.to_string())?
                        .decode()
                        .map_err(|err| err.to_string())?;
                }
                None => missing_parent = true,
            }
        }

        if missing_parent {
            boundaries.insert(hex.clone());
        } else {
            boundaries.remove(hex);
        }
    }

    if boundaries.is_empty() {
        return match std::fs::remove_file(path.join("shallow")) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        };
    }
    let mut contents = String::new();
    for hex in boundaries {
        contents.push_str(&hex);
        contents.push('\n');
    }

    crate::shallow::atomic_write(&path.join("shallow"), contents.as_bytes())
        .map_err(|err| err.to_string())
}

/// Publishes all selected Git references in one compare-and-swap transaction.
pub fn publish_references(
    path: &Path,
    source: &References,
    policy: Policy,
    progress: &mut Progress<'_>,
) -> Result<(), String> {
    for (name, id) in source {
        gix::refs::FullName::try_from(name.as_str()).map_err(|err| err.to_string())?;
        gix::ObjectId::from_hex(id.as_bytes()).map_err(|err| err.to_string())?;
    }
    loop {
        progress(ProgressEvent::Stage("Reading current Git reference IDs"))?;
        wait_for_references(path, progress)?;
        let raw = git(
            path,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads/",
                "refs/tags/",
            ],
            b"",
            progress,
        )?;
        let old = String::from_utf8_lossy(&raw)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .collect::<References>();
        let target = references(path, policy.branches, policy.tags, progress)?;
        let updates = updates(
            source,
            &target,
            policy,
            |old, new, progress| {
                Ok(git(
                    path,
                    &["merge-base", "--is-ancestor", old, new],
                    b"",
                    progress,
                )
                .is_ok())
            },
            progress,
        )?;
        progress(ProgressEvent::Stage("Preparing Git reference transaction"))?;
        let format = git(path, &["rev-parse", "--show-object-format"], b"", progress)?;
        let zero = "0".repeat(if format.starts_with(b"sha256") {
            64
        } else {
            40
        });
        let mut batch = String::from("start\n");
        let changes = reference_progress(&updates, &target);
        for (name, value) in updates {
            let expected = old.get(&name).unwrap_or(&zero);
            match value {
                Some(id) => writeln!(batch, "update {name} {id} {expected}")
                    .map_err(|err| err.to_string())?,
                None => {
                    writeln!(batch, "delete {name} {expected}").map_err(|err| err.to_string())?;
                }
            }
        }
        batch.push_str("prepare\ncommit\n");
        check_index(path, progress)?;
        progress(ProgressEvent::Stage("Publishing Git references"))?;
        match git(path, &["update-ref", "--stdin"], batch.as_bytes(), progress) {
            Ok(_) => {
                progress(changes)?;
                return Ok(());
            }
            Err(message)
                if message.contains("but expected")
                    || message.contains("reference already exists")
                    || message.contains("unable to resolve reference") =>
            {
                progress(ProgressEvent::Retry(
                    "Git references changed; re-reading before publication",
                ))?;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(message) => return Err(message),
        }
    }
}

fn wait_for_references(path: &Path, progress: &mut Progress<'_>) -> Result<(), String> {
    let mut waiting = false;
    loop {
        let mut locked = ["packed-refs.lock", "shallow.lock", "HEAD.lock"]
            .iter()
            .any(|name| path.join(name).exists());
        let mut pending = vec![path.join("refs")];
        while let Some(directory) = pending.pop() {
            let entries = match std::fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.to_string()),
            };
            for entry in entries {
                let entry = entry.map_err(|err| err.to_string())?;
                if entry.file_type().map_err(|err| err.to_string())?.is_dir() {
                    pending.push(entry.path());
                } else if entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "lock")
                {
                    locked = true;
                }
            }
        }
        if !locked {
            if waiting {
                progress(ProgressEvent::Resumed)?;
            }
            return Ok(());
        }
        waiting = true;
        progress(ProgressEvent::Waiting(format!(
            "Git reference locks in {}",
            path.display()
        )))?;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Describes a validated reference batch; report it only after publication succeeds.
pub fn reference_progress(
    updates: &BTreeMap<String, Option<String>>,
    previous: &References,
) -> ProgressEvent {
    let mut created = 0;
    let mut updated = 0;
    let mut deleted = 0;
    for (name, value) in updates {
        match value {
            None => deleted += 1,
            Some(_) if previous.contains_key(name) => updated += 1,
            Some(_) => created += 1,
        }
    }
    ProgressEvent::References {
        created,
        updated,
        deleted,
    }
}

#[cfg(test)]
mod tests {
    use gix::objs::Write as _;
    use test_case::test_case;

    use super::update_boundaries;

    #[test_case("missing")]
    #[test_case("wrong-type")]
    #[test_case("malformed")]
    #[test_case("corrupt")]
    fn boundary_errors_preserve_shallow(contents: &str) {
        let directory = tempfile::tempdir().unwrap();
        let repository = gix::init_bare(directory.path()).unwrap();
        let parent = match contents {
            "wrong-type" => repository.write_blob(b"not a commit").unwrap().detach(),
            "malformed" => repository
                .objects
                .write_buf(gix::objs::Kind::Commit, b"not a commit")
                .unwrap(),
            _ => gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap(),
        };
        if contents == "corrupt" {
            let hex = parent.to_string();
            let path = directory.path().join("objects").join(&hex[..2]);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(&hex[2..]), b"not compressed object data").unwrap();
        }

        let selected = if contents == "missing" {
            parent
        } else {
            let commit = format!(
                "tree {parent}\nparent {parent}\nauthor Tester <test@example.com> 0 \
                 +0000\ncommitter Tester <test@example.com> 0 +0000\n\ntest\n"
            );
            repository
                .objects
                .write_buf(gix::objs::Kind::Commit, commit.as_bytes())
                .unwrap()
        };
        let shallow_path = directory.path().join("shallow");
        let original = format!("{selected}\n");
        std::fs::write(&shallow_path, &original).unwrap();

        assert!(
            update_boundaries(
                directory.path(),
                &repository,
                &[selected.to_string()],
                &mut |_| Ok(()),
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(shallow_path).unwrap(), original);
        assert!(!directory.path().join("shallow.lock").exists());
    }
}
