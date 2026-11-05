// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::BufRead as _;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use super::FileChange;
use super::Result;
use super::fail;
use super::is_local_ref;
use super::read;
use super::wrap;
use crate::backend::CommitId;
use crate::object_id::ObjectId as _;
use crate::op_store::OpStore as _;
use crate::op_store::OperationId;
use crate::ref_name::RemoteName;
use crate::settings::UserSettings;
use crate::simple_op_store::SimpleOpStore;

fn is_shared_index(name: &str) -> bool {
    name.strip_prefix("sharedindex.").is_some_and(|hash| {
        matches!(hash.len(), 40 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(super) fn is_metadata_path(path: &Path) -> bool {
    if path
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return false;
    }
    let Some(name) = path.to_str() else {
        return false;
    };
    matches!(
        name,
        "HEAD"
            | "packed-refs"
            | "index"
            | "FETCH_HEAD"
            | "ORIG_HEAD"
            | "AUTO_MERGE"
            | "COMMIT_EDITMSG"
            | "MERGE_MSG"
            | "SQUASH_MSG"
            | "MERGE_RR"
    ) || is_shared_index(name)
        || [
            "logs",
            "rr-cache",
            "refs/heads",
            "refs/tags",
            "refs/jj/keep",
        ]
        .iter()
        .any(|prefix| path.starts_with(prefix) && path != Path::new(prefix))
}

fn regular_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_file() => read(path).map(Some),
        Ok(_) => fail(format!("Unsupported Git metadata file: {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(wrap(err)),
    }
}

fn remove_file(
    source: &Path,
    destination: &Path,
    path: &Path,
    files: &mut Vec<FileChange>,
) -> Result<()> {
    if let Some(before) = regular_file(path)? {
        files.push(FileChange {
            path: destination.join(path.strip_prefix(source).map_err(wrap)?),
            before: Some(before),
            after: None,
        });
    }
    Ok(())
}

fn remove_tree(
    source: &Path,
    destination: &Path,
    directory: &Path,
    files: &mut Vec<FileChange>,
) -> Result<()> {
    let metadata = match directory.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(wrap(err)),
    };
    if !metadata.file_type().is_dir() {
        return fail(format!(
            "Unsupported Git metadata directory: {}",
            directory.display()
        ));
    }
    for entry in fs::read_dir(directory).map_err(wrap)? {
        let entry = entry.map_err(wrap)?;
        if entry.path().extension() == Some(OsStr::new("lock")) {
            return fail(format!(
                "Git repository is busy: {}",
                entry.path().display()
            ));
        }
        if entry.file_type().map_err(wrap)?.is_dir() {
            remove_tree(source, destination, &entry.path(), files)?;
        } else {
            remove_file(source, destination, &entry.path(), files)?;
        }
    }
    Ok(())
}

struct RetainedHistory {
    heads: BTreeSet<CommitId>,
    refs: BTreeMap<String, BTreeSet<CommitId>>,
}

async fn retained_history(
    store: &SimpleOpStore,
    operation: &OperationId,
) -> Result<RetainedHistory> {
    let mut retained = RetainedHistory {
        heads: BTreeSet::new(),
        refs: BTreeMap::new(),
    };
    let mut pending = vec![operation.clone()];
    let mut seen_operations = BTreeSet::new();
    let mut seen_views = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen_operations.insert(id.clone()) {
            continue;
        }
        let operation = store.read_operation(&id).await.map_err(wrap)?;
        pending.extend(operation.parents);
        if let Some(predecessors) = operation.commit_predecessors {
            for (id, previous) in predecessors {
                retained.heads.insert(id);
                retained.heads.extend(previous);
            }
        }
        if !seen_views.insert(operation.view_id.clone()) {
            continue;
        }
        let view = store.read_view(&operation.view_id).await.map_err(wrap)?;
        for (prefix, targets) in [
            ("refs/heads/", &view.local_bookmarks),
            ("refs/tags/", &view.local_tags),
        ] {
            for (name, target) in targets {
                retained
                    .refs
                    .entry(format!("{prefix}{}", name.as_str()))
                    .or_default()
                    .extend(target.iter().flatten().cloned());
            }
        }
        for (name, target) in &view.git_refs {
            if is_local_ref(name.as_str()) {
                retained
                    .refs
                    .entry(name.as_str().to_owned())
                    .or_default()
                    .extend(target.iter().flatten().cloned());
            }
        }
        if let Some(remote) = view.remote_views.get(RemoteName::new("git")) {
            for (prefix, references) in [
                ("refs/heads/", &remote.bookmarks),
                ("refs/tags/", &remote.tags),
            ] {
                for (name, reference) in references {
                    retained
                        .refs
                        .entry(format!("{prefix}{}", name.as_str()))
                        .or_default()
                        .extend(reference.target.iter().flatten().cloned());
                }
            }
        }
        retained.heads.extend(
            crate::view::View::new(view, false)
                .all_referenced_commit_ids()
                .cloned(),
        );
    }
    retained
        .heads
        .retain(|id| id.as_bytes().iter().any(|byte| *byte != 0));
    Ok(retained)
}

fn git_command(program: &OsStr, directory: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(directory)
        .arg("--git-dir=.")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

fn check_retained_objects(
    program: &OsStr,
    directory: &Path,
    heads: &BTreeSet<CommitId>,
    mut required: BTreeMap<Vec<u8>, String>,
) -> Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    let temp = std::env::var_os("TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let mut input = tempfile::tempfile_in(&temp).map_err(wrap)?;
    for id in heads {
        writeln!(input, "{}", id.hex()).map_err(wrap)?;
    }
    input.rewind().map_err(wrap)?;
    let mut output = tempfile::tempfile_in(&temp).map_err(wrap)?;
    let result = git_command(program, directory)
        .args(["rev-list", "--objects", "--no-object-names", "--stdin"])
        .stdin(input)
        .stdout(output.try_clone().map_err(wrap)?)
        .output()
        .map_err(wrap)?;
    if !result.status.success() {
        return fail(String::from_utf8_lossy(&result.stderr));
    }
    output.rewind().map_err(wrap)?;
    for line in std::io::BufReader::new(output).split(b'\n') {
        required.remove(&line.map_err(wrap)?);
        if required.is_empty() {
            return Ok(());
        }
    }
    let (_, reason) = required
        .first_key_value()
        .expect("unretained objects remain");
    fail(format!(
        "{reason}. Preserve it in kk before running kk migrate."
    ))
}

fn clean_packed_refs(
    git: &gix::Repository,
    destination: &Path,
    files: &mut Vec<FileChange>,
) -> Result<()> {
    let Some(before) = regular_file(&git.path().join("packed-refs"))? else {
        return Ok(());
    };
    let buffer = gix::refs::packed::Buffer::from_bytes(&before, git.object_hash()).map_err(wrap)?;
    let mut after = Vec::new();
    if before.starts_with(b"#") {
        after.extend(
            before
                .split_inclusive(|byte| *byte == b'\n')
                .next()
                .unwrap(),
        );
    }
    let mut changed = false;
    for reference in buffer.iter().map_err(wrap)? {
        let reference = reference.map_err(wrap)?;
        let name = reference.name.as_bstr();
        if name.starts_with(b"refs/heads/") || name.starts_with(b"refs/tags/") {
            changed = true;
            continue;
        }
        after.extend_from_slice(reference.target);
        after.push(b' ');
        after.extend_from_slice(name);
        after.push(b'\n');
        if let Some(peeled) = reference.object {
            after.push(b'^');
            after.extend_from_slice(peeled);
            after.push(b'\n');
        }
    }
    if changed {
        files.push(FileChange {
            path: destination.join("packed-refs"),
            before: Some(before),
            after: Some(after),
        });
    }
    Ok(())
}

pub(super) async fn collect(
    settings: &UserSettings,
    git: &gix::Repository,
    destination: &Path,
    store: &SimpleOpStore,
    operation: &OperationId,
) -> Result<Vec<FileChange>> {
    let retained = retained_history(store, operation).await?;
    collect_retained(settings, git, destination, &retained)
}

pub(super) fn inspect_git_import(
    settings: &UserSettings,
    git: &gix::Repository,
    heads: BTreeSet<CommitId>,
    refs: BTreeMap<String, BTreeSet<CommitId>>,
) -> Result<()> {
    collect_retained(settings, git, git.path(), &RetainedHistory { heads, refs })?;
    Ok(())
}

fn collect_retained(
    settings: &UserSettings,
    git: &gix::Repository,
    destination: &Path,
    retained: &RetainedHistory,
) -> Result<Vec<FileChange>> {
    let source = git.path();
    let mut files = Vec::new();
    for directory in ["logs", "refs/heads", "refs/tags", "rr-cache"] {
        remove_tree(source, destination, &source.join(directory), &mut files)?;
    }
    for name in [
        "FETCH_HEAD",
        "ORIG_HEAD",
        "AUTO_MERGE",
        "COMMIT_EDITMSG",
        "MERGE_MSG",
        "SQUASH_MSG",
        "MERGE_RR",
    ] {
        remove_file(source, destination, &source.join(name), &mut files)?;
    }
    for entry in fs::read_dir(source).map_err(wrap)? {
        let entry = entry.map_err(wrap)?;
        let name = entry.file_name();
        if name == "index" || name.to_str().is_some_and(is_shared_index) {
            remove_file(source, destination, &entry.path(), &mut files)?;
        }
    }
    clean_packed_refs(git, destination, &mut files)?;

    let mut directories = vec![source.to_owned()];
    if source.join("worktrees").is_dir() {
        for entry in fs::read_dir(source.join("worktrees")).map_err(wrap)? {
            directories.push(entry.map_err(wrap)?.path());
        }
    }
    let mut required = BTreeMap::new();
    for directory in &directories {
        let work_git = gix::open_opts(
            directory,
            gix::open::Options::default().open_path_as_is(true),
        )
        .map_err(wrap)?;
        let head = work_git.head().map_err(wrap)?;
        if !head.is_unborn() {
            let reference = work_git.find_reference("HEAD").map_err(wrap)?;
            if let Some(id) = reference.target().try_id()
                && work_git.find_object(id).map_err(wrap)?.kind != gix::objs::Kind::Commit
            {
                return fail(format!(
                    "Git HEAD in {} does not point to a commit; preserve it before migration.",
                    directory.display()
                ));
            }
            let id = work_git.head_id().map_err(wrap)?;
            work_git.find_commit(id).map_err(wrap)?;
            required.insert(
                id.to_string().into_bytes(),
                format!(
                    "Git HEAD in {} has a commit not retained by kk",
                    directory.display()
                ),
            );
            if directory == source {
                let before =
                    regular_file(&source.join("HEAD"))?.ok_or_else(|| wrap("Missing Git HEAD"))?;
                files.push(FileChange {
                    path: destination.join("HEAD"),
                    before: Some(before),
                    after: Some(b"ref: refs/heads/kk-unborn\n".to_vec()),
                });
            }
        }
    }
    if files.is_empty() && directories.len() == 1 {
        return Ok(files);
    }

    let references = git.references().map_err(wrap)?;
    let references = references
        .all()
        .map_err(wrap)?
        .map(|r| r.map(|r| r.detach()).map_err(wrap))
        .collect::<Result<Vec<_>>>()?;
    let remote_tags: BTreeSet<_> = references
        .iter()
        .filter(|r| r.name.as_bstr().starts_with(b"refs/jj/remote-tags/"))
        .filter_map(|r| r.target.try_id().map(ToOwned::to_owned))
        .collect();
    for file in &files {
        let relative = file.path.strip_prefix(destination).map_err(wrap)?;
        if !is_metadata_path(relative) {
            return fail(format!(
                "Unsupported Git metadata path: {}",
                file.path.display()
            ));
        }
        if (relative.starts_with("refs/heads") || relative.starts_with("refs/tags"))
            && !references
                .iter()
                .any(|reference| reference.name.to_path().is_ok_and(|path| path == relative))
        {
            return fail(format!(
                "Unrecognized Git reference file: {}",
                file.path.display()
            ));
        }
    }
    for reference in &references {
        let name = reference.name.as_bstr();
        if !name.starts_with(b"refs/heads/") && !name.starts_with(b"refs/tags/") {
            continue;
        }
        let name = str::from_utf8(name).map_err(wrap)?;
        let oid = reference.target.try_id().ok_or_else(|| {
            wrap(format!(
                "Symbolic Git reference {name} must be resolved before migration."
            ))
        })?;
        let object = git.find_object(oid).map_err(wrap)?;
        if object.kind == gix::objs::Kind::Tag && !remote_tags.contains(oid) {
            return fail(format!(
                "Git tag {name} has a tag annotation not retained by a remote tag; preserve it \
                 before migration."
            ));
        }
        let commit = object.peel_to_commit().map_err(wrap)?;
        let id = CommitId::from_bytes(commit.id.as_bytes());
        if !retained.refs.get(name).is_some_and(|ids| ids.contains(&id)) {
            return fail(format!(
                "Git reference {name} has a name or target not retained by kk; preserve it before \
                 migration."
            ));
        }
    }

    let program: PathBuf = settings.get("git.executable-path").map_err(wrap)?;
    for directory in &directories {
        if regular_file(&directory.join("index"))?.is_some() {
            let result = git_command(program.as_os_str(), directory)
                .env("GIT_INDEX_FILE", directory.join("index"))
                .args([
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                    "--filter=object:type=blob",
                    "--filter-provided-objects",
                    "--single-worktree",
                    "--indexed-objects",
                ])
                .output()
                .map_err(wrap)?;
            if !result.status.success() {
                return fail(String::from_utf8_lossy(&result.stderr));
            }
            for id in result
                .stdout
                .split(|byte| *byte == b'\n')
                .filter(|id| !id.is_empty())
            {
                required.insert(
                    id.to_vec(),
                    format!(
                        "The Git index in {} contains file content not retained by kk",
                        directory.display()
                    ),
                );
            }
        }
        for name in ["FETCH_HEAD", "ORIG_HEAD", "AUTO_MERGE"] {
            if let Some(bytes) = regular_file(&directory.join(name))? {
                for line in bytes
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                {
                    let hex = line
                        .split(|byte| byte.is_ascii_whitespace())
                        .next()
                        .unwrap();
                    let oid = gix::ObjectId::from_hex(hex).map_err(wrap)?;
                    if !remote_tags.contains(&oid) {
                        required.insert(
                            hex.to_vec(),
                            format!(
                                "Git {name} in {} references an object not retained by kk",
                                directory.display()
                            ),
                        );
                    }
                }
            }
        }
    }
    check_retained_objects(program.as_os_str(), source, &retained.heads, required)?;

    // Keep operation-history roots reachable even when Git mirrors were their
    // only physical references. Migration itself never collects objects.
    for id in &retained.heads {
        let name = format!("refs/jj/keep/{}", id.hex());
        if let Some(reference) = git.try_find_reference(name.as_str()).map_err(wrap)? {
            if reference
                .target()
                .try_id()
                .is_none_or(|oid| oid.as_bytes() != id.as_bytes())
            {
                return fail(format!(
                    "Unexpected target of Git protection reference {name}"
                ));
            }
        } else {
            let path = source.join(&name);
            if path.with_extension("lock").exists() {
                return fail(format!("Git repository is busy: {}", path.display()));
            }
            files.push(FileChange {
                path: destination.join(name),
                before: None,
                after: Some(format!("{}\n", id.hex()).into_bytes()),
            });
        }
    }
    Ok(files)
}
