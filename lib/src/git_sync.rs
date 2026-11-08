// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

//! Offline object and reference exchange with an independent Git repository.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use crate::backend::CommitId;

/// Local reference names and peeled commit targets.
pub type References = BTreeMap<String, String>;

/// Executes Git without inherited repository overrides, hooks or network access.
pub fn git(path: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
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
            return Ok(output.stdout);
        }
        let message = String::from_utf8_lossy(&output.stderr).into_owned();
        if message.contains(".lock") && message.contains("File exists") {
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        return Err(message);
    }
}

/// Reads local branches and tags, treating annotated tags as lightweight tags.
pub fn references(path: &Path, branches: bool, tags: bool) -> Result<References, String> {
    wait_for_references(path)?;
    let output = git(
        path,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
        b"",
    )?;
    let mut refs = References::new();
    for line in String::from_utf8_lossy(&output).lines() {
        let (id, name) = line
            .split_once(' ')
            .ok_or_else(|| "Invalid Git reference listing".to_owned())?;
        if !(branches && name.starts_with("refs/heads/") || tags && name.starts_with("refs/tags/"))
        {
            continue;
        }
        let value = git(
            path,
            &["rev-parse", "--verify", &format!("{id}^{{commit}}")],
            b"",
        )?;
        refs.insert(
            name.to_owned(),
            String::from_utf8_lossy(&value).trim().to_owned(),
        );
    }
    Ok(refs)
}

/// Refuses unresolved index entries without touching the index or worktree.
pub fn check_index(path: &Path) -> Result<(), String> {
    if !git(path, &["ls-files", "--unmerged"], b"")?.is_empty() {
        return Err("Git index contains unresolved conflicts".to_owned());
    }
    Ok(())
}

/// Copies exact commits and their snapshot closure, without following parents.
pub fn copy_objects(
    source: &gix::Repository,
    destination: &gix::Repository,
    ids: &[String],
) -> Result<(), String> {
    use gix::objs::Write as _;
    if source.object_hash() != destination.object_hash() {
        return Err("Git and kk use different object hash algorithms".to_owned());
    }
    let mut objects = BTreeSet::new();
    let mut roots = Vec::new();
    for hex in ids {
        let id = gix::ObjectId::from_hex(hex.as_bytes()).map_err(|err| err.to_string())?;
        let commit = source.find_commit(id).map_err(|err| err.to_string())?;
        let tree = commit.tree_id().map_err(|err| err.to_string())?.detach();
        roots.push(tree);
        objects.insert(id);
    }
    objects.extend(crate::bundle::tree_objects(source, roots).map_err(|err| err.to_string())?);
    // Validate the complete selection before writing objects.
    for id in objects {
        if destination
            .try_find_object(id)
            .map_err(|err| err.to_string())?
            .is_some()
        {
            continue;
        }
        let object = source.find_object(id).map_err(|err| err.to_string())?;
        destination
            .objects
            .write_buf(object.kind, &object.data)
            .map_err(|err| err.to_string())?;
    }
    Ok(())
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
    mut ancestor: impl FnMut(&str, &str) -> Result<bool, String>,
) -> Result<BTreeMap<String, Option<String>>, String> {
    let mut updates = BTreeMap::new();
    for (name, new) in source {
        if let Some(old) = target.get(name) {
            if old == new {
                continue;
            }
            let tag = name.starts_with("refs/tags/");
            let allowed = if tag {
                policy.force_tags
            } else {
                policy.force_branches || ancestor(old, new)?
            };
            if !allowed {
                return Err(format!(
                    "Refusing to overwrite {name}; enable the corresponding force option"
                ));
            }
        }
        updates.insert(name.clone(), Some(new.clone()));
    }
    for name in target.keys() {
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
    pub fn acquire(path: std::path::PathBuf) -> Result<Self, String> {
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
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

/// Recomputes affected shallow boundaries without following missing parent edges.
pub fn update_boundaries(
    path: &Path,
    repository: &gix::Repository,
    ids: &[String],
) -> Result<(), String> {
    let _lock = GitLock::acquire(path.join("shallow.lock"))?;
    let mut candidates = BTreeSet::new();
    match std::fs::read_to_string(path.join("shallow")) {
        Ok(value) => candidates.extend(value.lines().map(str::to_owned)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.to_string()),
    }
    candidates.extend(ids.iter().cloned());
    let mut boundaries = String::new();
    for hex in candidates {
        let id = gix::ObjectId::from_hex(hex.as_bytes()).map_err(|err| err.to_string())?;
        let commit = repository.find_commit(id).map_err(|err| err.to_string())?;
        if commit
            .parent_ids()
            .any(|parent| repository.find_commit(parent.detach()).is_err())
        {
            boundaries.push_str(&hex);
            boundaries.push('\n');
        }
    }
    crate::shallow::atomic_write(&path.join("shallow"), boundaries.as_bytes())
        .map_err(|err| err.to_string())
}

/// Publishes all selected Git references in one compare-and-swap transaction.
pub fn publish_references(path: &Path, source: &References, policy: Policy) -> Result<(), String> {
    for (name, id) in source {
        gix::refs::FullName::try_from(name.as_str()).map_err(|err| err.to_string())?;
        gix::ObjectId::from_hex(id.as_bytes()).map_err(|err| err.to_string())?;
    }
    loop {
        wait_for_references(path)?;
        let raw = git(
            path,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads/",
                "refs/tags/",
            ],
            b"",
        )?;
        let old = String::from_utf8_lossy(&raw)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, id)| (name.to_owned(), id.to_owned()))
            .collect::<References>();
        let target = references(path, policy.branches, policy.tags)?;
        let updates = updates(source, &target, policy, |old, new| {
            Ok(git(path, &["merge-base", "--is-ancestor", old, new], b"").is_ok())
        })?;
        let format = git(path, &["rev-parse", "--show-object-format"], b"")?;
        let zero = "0".repeat(if format.starts_with(b"sha256") {
            64
        } else {
            40
        });
        let mut batch = String::from("start\n");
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
        check_index(path)?;
        match git(path, &["update-ref", "--stdin"], batch.as_bytes()) {
            Ok(_) => return Ok(()),
            Err(message)
                if message.contains("but expected")
                    || message.contains("reference already exists")
                    || message.contains("unable to resolve reference") =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(message) => return Err(message),
        }
    }
}

fn wait_for_references(path: &Path) -> Result<(), String> {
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
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
