// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;
use sha2::Sha256;
use walkdir::WalkDir;

use crate::artifacts::Artifact;
use crate::util;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct FileState {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
}

impl FileState {
    fn read(path: &Path) -> Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_file(),
            "not a regular build file: {}",
            path.display()
        );
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            mode: metadata.mode(),
        })
    }
}

#[derive(Deserialize, Serialize)]
struct SourceState {
    state: FileState,
    artifact: Artifact,
}

#[derive(Deserialize, Serialize)]
struct OwnedFile {
    #[serde(flatten)]
    artifact: Artifact,
    #[serde(default)]
    state: Option<FileState>,
}

fn cache_record(cache: &Path, checksum: &str) -> PathBuf {
    cache.join(format!("{checksum}.json"))
}

fn cached_state(cache: &Path, item: &Artifact) -> Option<FileState> {
    let saved: FileState = util::read_json(&cache_record(cache, &item.sha256)).ok()?;
    let actual = FileState::read(&cache.join(&item.sha256)).ok()?;
    (actual == saved && actual.size == item.size).then_some(actual)
}

fn publish(cache: &Path, temporary: &Path, item: &Artifact) -> Result<()> {
    let lease = util::lock_file(&cache.join("locks").join(&item.sha256))?;
    lease.lock()?;
    if cached_state(cache, item).is_some() {
        fs::remove_file(temporary)?;
        return Ok(());
    }

    let blob = cache.join(&item.sha256);
    fs::rename(temporary, &blob)?;
    util::write_json(&cache_record(cache, &item.sha256), &FileState::read(&blob)?)
}

fn capture(source: &Path, cache: &Path, relative: &Path, before: &FileState) -> Result<Artifact> {
    let temporary = cache.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<Artifact> {
        let mut input = File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 65536];
        let mut size = 0;
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count])?;
            hash.update(&buffer[..count]);
            size += count as u64;
        }
        output.sync_all()?;
        ensure!(
            FileState::read(source)? == *before && size == before.size,
            "build file changed during capture: {}",
            source.display()
        );
        let item = Artifact {
            path: relative.into(),
            sha256: format!("{:x}", hash.finalize()),
            size,
            mode: before.mode & 0o777,
        };
        publish(cache, &temporary, &item)?;
        Ok(item)
    })();
    if result.is_err() {
        drop(fs::remove_file(&temporary));
    }
    result
}

pub fn validate_path(path: &Path) -> Result<()> {
    util::relative(path)?;
    ensure!(
        path.components()
            .any(|part| matches!(part, Component::Normal(_)))
            && path.components().all(|part| match part {
                Component::Normal(name) => ![".kk", ".git", ".jj"]
                    .iter()
                    .any(|reserved| name == *reserved),
                _ => true,
            }),
        "invalid build-files path: {}",
        path.display()
    );
    Ok(())
}

fn checked_path(root: &Path, relative: &Path) -> Result<PathBuf> {
    validate_path(relative)?;
    let mut path = root.to_path_buf();
    for part in relative.components() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                !metadata.is_symlink(),
                "symlink in build-files path: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

/// Capture explicit files independently of repository tracking and ignore rules.
pub fn snapshot(root: &Path, paths: &[PathBuf], destination: &Path) -> Result<Vec<Artifact>> {
    let mut selected = BTreeSet::new();
    for relative in paths {
        let path = checked_path(root, relative)?;
        ensure!(
            !destination.starts_with(&path),
            "build-files cannot include its job staging directory"
        );
        for entry in WalkDir::new(&path).follow_links(false) {
            let entry = entry?;
            let relative = entry.path().strip_prefix(root)?;
            validate_path(relative)?;
            if entry.file_type().is_dir() {
                continue;
            }

            ensure!(
                entry.file_type().is_file(),
                "build-files requires regular files: {}",
                entry.path().display()
            );
            selected.insert(relative.to_path_buf());
        }
    }

    util::private_dir(destination)?;
    let mut manifest = Vec::new();
    for relative in selected {
        let source = checked_path(root, &relative)?;
        let state = FileState::read(&source)?;
        let key = util::digest(source.as_os_str().as_encoded_bytes());
        let record = destination.join("sources").join(format!("{key}.json"));
        let saved: Option<SourceState> = util::read_json(&record).ok();
        let item = if let Some(saved) = saved.filter(|saved| {
            saved.state == state && cached_state(destination, &saved.artifact).is_some()
        }) {
            Artifact {
                path: relative,
                ..saved.artifact
            }
        } else {
            let item = capture(&source, destination, &relative, &state)?;
            util::write_json(
                &record,
                &SourceState {
                    state,
                    artifact: item.clone(),
                },
            )?;
            item
        };
        manifest.push(item);
    }
    Ok(manifest)
}

pub fn validate_manifest(manifest: &[Artifact]) -> Result<()> {
    let mut paths = BTreeSet::new();
    for item in manifest {
        validate_path(&item.path)?;
        ensure!(
            paths.insert(item.path.clone()),
            "duplicate build-files path"
        );
        ensure!(item.mode & !0o777 == 0, "invalid build-files permissions");
        ensure!(
            item.sha256.len() == 64 && item.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid build-files checksum"
        );
    }
    for path in &paths {
        ensure!(
            !path
                .ancestors()
                .skip(1)
                .any(|parent| paths.contains(parent)),
            "overlapping build-files paths"
        );
    }
    Ok(())
}

#[cfg(test)]
pub fn receive(root: &Path, manifest: &[Artifact], input: &mut impl std::io::Read) -> Result<()> {
    validate_manifest(manifest)?;
    util::private_dir(root)?;
    for item in manifest {
        crate::artifacts::receive_file(root, item, input)?;
    }
    Ok(())
}

/// Negotiate from clean cache records without reading cached file contents.
pub fn prepare_cached(cache: &Path, root: &Path, manifest: &[Artifact]) -> Result<Vec<usize>> {
    validate_manifest(manifest)?;
    util::private_dir(cache)?;
    util::private_dir(root)?;
    let mut missing = Vec::new();
    let mut requested = BTreeSet::new();
    for (index, item) in manifest.iter().enumerate() {
        if cached_state(cache, item).is_none() && requested.insert((item.sha256.clone(), item.size))
        {
            missing.push(index);
        }
    }
    Ok(missing)
}

pub fn receive_cached(
    cache: &Path,
    root: &Path,
    manifest: &[Artifact],
    missing: &[usize],
    input: &mut impl std::io::Read,
) -> Result<()> {
    for &index in missing {
        let item = manifest
            .get(index)
            .context("invalid missing build-file index")?;
        crate::artifacts::receive_file(root, item, input)?;
        let temporary = cache.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let result = (|| -> Result<()> {
            fs::copy(root.join(&item.path), &temporary)?;
            publish(cache, &temporary, item)?;
            Ok(())
        })();
        if result.is_err() {
            drop(fs::remove_file(&temporary));
        }
        result?;
    }
    for item in manifest {
        ensure!(
            cached_state(cache, item).is_some(),
            "build-file cache changed during synchronization"
        );
    }
    Ok(())
}

pub fn send(root: &Path, manifest: &[Artifact], output: &mut impl std::io::Write) -> Result<()> {
    for item in manifest {
        let source = root.join(&item.sha256);
        let before = cached_state(root, item).context("build-files snapshot changed")?;
        let copied = std::io::copy(&mut File::open(source)?.take(item.size), output)?;
        ensure!(copied == item.size, "build-files snapshot truncated");
        ensure!(
            cached_state(root, item).as_ref() == Some(&before),
            "build-files snapshot changed during upload"
        );
    }
    output.flush()?;
    Ok(())
}

/// Journal ownership before installation so a later job can clean interrupted overlays.
pub fn install(staging: &Path, work: &Path, manifest: &[Artifact], journal: &Path) -> Result<()> {
    validate_manifest(manifest)?;
    for item in manifest {
        let target = checked_path(work, &item.path)?;
        ensure!(
            !target.exists(),
            "build-files would overwrite existing file: {}",
            target.display()
        );
    }

    let mut owned: Vec<_> = manifest
        .iter()
        .cloned()
        .map(|artifact| OwnedFile {
            artifact,
            state: None,
        })
        .collect();
    util::write_json(journal, &owned)?;
    for (index, item) in manifest.iter().enumerate() {
        let target = checked_path(work, &item.path)?;
        fs::create_dir_all(target.parent().context("build file has no parent")?)?;
        let output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        let result = (|| -> Result<()> {
            let before = cached_state(staging, item).context("build-files cache is dirty")?;
            let copied = fs::copy(staging.join(&item.sha256), &target)?;
            ensure!(
                copied == item.size && cached_state(staging, item).as_ref() == Some(&before),
                "build-files cache changed during installation"
            );
            fs::set_permissions(&target, fs::Permissions::from_mode(item.mode))?;
            output.sync_all()?;
            owned[index].state = Some(FileState::read(&target)?);
            util::write_json(journal, &owned)?;
            Ok(())
        })();
        if result.is_err() {
            drop(fs::remove_file(&target));
        }
        result?;
    }
    Ok(())
}

pub fn cleanup(work: &Path, journal: &Path) -> Result<()> {
    if !journal.exists() {
        return Ok(());
    }

    let owned: Vec<OwnedFile> = util::read_json(journal)?;
    let manifest: Vec<_> = owned.iter().map(|file| file.artifact.clone()).collect();
    validate_manifest(&manifest)?;
    // Check every file before deleting any; preserve externally changed inputs.
    for file in &owned {
        let item = &file.artifact;
        let path = checked_path(work, &item.path)?;
        if path.exists() {
            let unchanged = match &file.state {
                Some(state) => FileState::read(&path)? == *state,
                // Older or interrupted installation journals have no stat receipt.
                None => fs::metadata(&path)?.is_file() && util::file_digest(&path)? == item.sha256,
            };
            ensure!(
                unchanged,
                "uploaded build file changed; inspect before retrying: {}",
                path.display()
            );
        }
    }

    for item in &manifest {
        let path = checked_path(work, &item.path)?;
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    fs::remove_file(journal)?;
    Ok(())
}
