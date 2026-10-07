// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Initial local clones can check connectivity during Git's index-pack pass.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use bstr::ByteSlice as _;

use super::{
    GitFetchError, GitSubprocessCallback, GitSubprocessContext, GitSubprocessError, RefSpec,
    RemoteName, add_ref,
};

fn supported_url(repo: &gix::Repository, remote: &RemoteName) -> Option<gix::Url> {
    let configured = repo.try_find_remote(remote.as_str())?.ok()?;
    let url = configured.url(gix::remote::Direction::Fetch)?;
    if url.scheme != gix::url::Scheme::File || url.host().is_some() || url.path.contains(&b'%') {
        return None;
    }
    let path = gix::path::from_bstr(url.path.as_bstr()).ok()?;
    if !path.is_absolute() {
        return None;
    }
    // A staged Git directory has a different path and a different local config.
    // Keep conditional config, custom fetch policies and hooks on the fetch path.
    let config = repo.config_snapshot();
    for section in config.plumbing().sections() {
        let name = section.header().name();
        if [
            b"includeIf".as_slice(),
            b"url",
            b"clone",
            b"fetch",
            b"transfer",
            b"fsck",
            b"uploadpack",
        ]
        .iter()
        .any(|key| name.eq_ignore_ascii_case(key))
        {
            return None;
        }
        if name.eq_ignore_ascii_case(b"remote")
            && section
                .header()
                .subsection_name()
                .is_some_and(|s| s == remote.as_str())
            && section
                .value_names()
                .any(|key| !key.eq_ignore_ascii_case("url") && !key.eq_ignore_ascii_case("fetch"))
        {
            return None;
        }
        if name.eq_ignore_ascii_case(b"core")
            && section
                .value_names()
                .any(|k| k.eq_ignore_ascii_case("hooksPath") || k.eq_ignore_ascii_case("fsync"))
        {
            return None;
        }
    }
    if std::env::var_os("GIT_CONFIG_PARAMETERS").is_some()
        || std::env::var_os("GIT_CONFIG_COUNT").is_some_and(|count| count != "0")
        || repo.git_dir().join("hooks/reference-transaction").exists()
        || repo.git_dir().join("objects/info/alternates").exists()
        || [
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_NAMESPACE",
        ]
        .iter()
        .any(|var| std::env::var_os(var).is_some())
    {
        return None;
    }
    let source = gix::open(&*path).ok()?;
    let head = source.head().ok()?;
    let source_config = source.config_snapshot();
    if head.is_unborn()
        || !head.referent_name()?.as_bstr().starts_with(b"refs/heads/")
        || source.is_shallow().ok()?
        || source.object_hash() != repo.object_hash()
        || source_config.string("extensions.partialClone").is_some()
        || source_config.plumbing().sections().any(|section| {
            section.header().name().eq_ignore_ascii_case(b"remote")
                && section
                    .value_names()
                    .any(|key| key.eq_ignore_ascii_case("promisor"))
        })
    {
        return None;
    }
    Some(url.clone())
}

// Git clone normally produces a single self-contained pack. Other layouts
// can be fetched by the normal path without publishing any staged references.
fn pack_files(
    objects: &Path,
    hash: gix::hash::Kind,
) -> io::Result<Option<Vec<std::path::PathBuf>>> {
    for entry in fs::read_dir(objects)? {
        let entry = entry?;
        if entry.file_name() != "pack" && entry.file_name() != "info" {
            return Ok(None);
        }
    }
    if fs::read_dir(objects.join("info"))?.next().is_some() {
        return Ok(None);
    }
    let mut files = Vec::new();
    let mut stem = None;
    for entry in fs::read_dir(objects.join("pack"))? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            return Ok(None);
        };
        let Some(hex) = name.strip_prefix("pack-") else {
            return Ok(None);
        };
        if !entry.file_type()?.is_file()
            || hex.len() != hash.len_in_bytes() * 2
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
            || stem.as_ref().is_some_and(|previous| previous != name)
            || !matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("pack" | "idx" | "rev")
            )
        {
            return Ok(None);
        }
        stem.get_or_insert_with(|| name.to_owned());
        files.push(path);
    }
    if !files.is_empty()
        && !["pack", "idx"].iter().all(|ext| {
            files
                .iter()
                .any(|p| p.extension().is_some_and(|v| v == *ext))
        })
    {
        return Ok(None);
    }
    files.sort_by_key(|p| p.extension().is_some_and(|v| v == "idx"));
    Ok(Some(files))
}

pub(super) fn try_fetch(
    repo: &gix::Repository,
    ctx: &GitSubprocessContext,
    remote: &RemoteName,
    refspecs: &[RefSpec],
    callback: &mut dyn GitSubprocessCallback,
) -> Result<bool, GitFetchError> {
    let [heads, tags] = refspecs else {
        return Ok(false);
    };
    if heads.source.as_deref() != Some("refs/heads/*")
        || tags.source.as_deref() != Some("refs/tags/*")
    {
        return Ok(false);
    }
    let Some(url) = supported_url(repo, remote) else {
        return Ok(false);
    };
    let prefixes = [
        heads.destination.trim_end_matches('*'),
        tags.destination.trim_end_matches('*'),
    ];
    let mapped = |name: &[u8]| {
        prefixes
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()))
    };
    for reference in repo.references().map_err(failure)?.all().map_err(failure)? {
        if mapped(reference.map_err(failure)?.name().as_bstr()) {
            return Ok(false);
        }
    }
    let dir = tempfile::Builder::new()
        .prefix("initial-clone-")
        .tempdir_in(repo.git_dir())
        .map_err(failure)?;
    ctx.clone_initial_pack(&url, remote, refspecs, dir.path(), callback)?;
    let stage = gix::open(dir.path()).map_err(failure)?;
    // Git clone can fetch a detached HEAD outside the requested namespaces.
    // Check the snapshot actually received, as the source can change in flight.
    let head = stage.head().map_err(failure)?;
    if head.is_detached()
        || head.is_unborn()
        || stage.object_hash() != repo.object_hash()
        || stage.is_shallow().map_err(failure)?
    {
        return Ok(false);
    }
    let mut refs = BTreeMap::new();
    for reference in stage
        .references()
        .map_err(failure)?
        .all()
        .map_err(failure)?
    {
        let reference = reference.map_err(failure)?;
        let Some(id) = reference.try_id() else {
            return Ok(false);
        };
        refs.insert(reference.name().to_owned(), id.detach());
    }
    let mut edits = Vec::new();
    for (name, id) in &refs {
        let bytes = name.as_bstr().as_bytes();
        if mapped(bytes) {
            // Fetch porcelain reports a non-UTF-8 destination name as an error.
            if str::from_utf8(bytes).is_err() {
                return Ok(false);
            }
            edits.push(add_ref(
                name.clone(),
                gix::refs::Target::Object(*id),
                "initial fetch".into(),
            ));
        } else if let Some(branch) = bytes.strip_prefix(b"refs/heads/") {
            let tracking = [prefixes[0].as_bytes(), branch].concat();
            let tracking = gix::refs::FullName::try_from(tracking.as_bstr()).map_err(failure)?;
            if refs.get(&tracking) != Some(id) {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    let Some(files) =
        pack_files(&dir.path().join("objects"), repo.object_hash()).map_err(failure)?
    else {
        return Ok(false);
    };
    if files.is_empty() {
        return Ok(edits.is_empty());
    }
    let live = repo.git_dir().join("objects/pack");
    let name = files[0].file_stem().unwrap().to_str().unwrap();
    let keep = match tempfile::Builder::new()
        .prefix(name)
        .suffix(".keep")
        .rand_bytes(0)
        .tempfile_in(&live)
    {
        Ok(keep) => keep,
        Err(_) => return Ok(false),
    };
    for file in files {
        fs::File::open(&file)
            .and_then(|f| f.sync_all())
            .map_err(failure)?;
        if let Err(err) = fs::hard_link(&file, live.join(file.file_name().unwrap()))
            && err.kind() != io::ErrorKind::AlreadyExists
        {
            return Ok(false);
        }
    }
    #[cfg(unix)]
    fs::File::open(&live)
        .and_then(|f| f.sync_all())
        .map_err(failure)?;
    repo.edit_references(edits).map_err(failure)?;
    drop(keep);
    Ok(true)
}

fn failure(err: impl std::fmt::Display) -> GitSubprocessError {
    GitSubprocessError::External(err.to_string())
}
