// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use walkdir::WalkDir;

use crate::artifacts::Artifact;
use crate::util;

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
        let metadata = fs::metadata(&source)?;
        let item = Artifact {
            path: relative,
            sha256: util::file_digest(&source)?,
            size: metadata.len(),
            mode: metadata.permissions().mode() & 0o777,
        };
        crate::artifacts::receive_file(destination, &item, &mut File::open(&source)?)?;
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

/// Copy verified cached contents into the job snapshot before negotiating uploads.
pub fn prepare_cached(cache: &Path, root: &Path, manifest: &[Artifact]) -> Result<Vec<usize>> {
    validate_manifest(manifest)?;
    util::private_dir(cache)?;
    util::private_dir(root)?;
    let mut missing = Vec::new();
    let mut requested = BTreeSet::new();
    for (index, item) in manifest.iter().enumerate() {
        let blob = cache.join(&item.sha256);
        let valid = fs::symlink_metadata(&blob)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == item.size)
            && util::file_digest(&blob).is_ok_and(|digest| digest == item.sha256);
        if valid {
            crate::artifacts::receive_file(root, item, &mut File::open(blob)?)?;
        } else if requested.insert((item.sha256.clone(), item.size)) {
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
            fs::rename(&temporary, cache.join(&item.sha256))?;
            Ok(())
        })();
        if result.is_err() {
            drop(fs::remove_file(&temporary));
        }
        result?;
    }
    // Identical content at different paths is transmitted only once. Permissions
    // remain per-file metadata and are applied when installing the job snapshot.
    for item in manifest {
        if !root.join(&item.path).exists() {
            crate::artifacts::receive_file(root, item, &mut File::open(cache.join(&item.sha256))?)?;
        }
    }
    Ok(())
}

pub fn send(root: &Path, manifest: &[Artifact], output: &mut impl std::io::Write) -> Result<()> {
    for item in manifest {
        let source = checked_path(root, &item.path)?;
        ensure!(
            util::file_digest(&source)? == item.sha256,
            "build-files snapshot changed"
        );
        let copied = std::io::copy(&mut File::open(source)?.take(item.size), output)?;
        ensure!(copied == item.size, "build-files snapshot truncated");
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

    util::write_json(journal, &manifest)?;
    for item in manifest {
        let target = checked_path(work, &item.path)?;
        fs::create_dir_all(target.parent().context("build file has no parent")?)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        let result = (|| -> Result<()> {
            std::io::copy(&mut File::open(staging.join(&item.path))?, &mut output)?;
            ensure!(
                util::file_digest(&target)? == item.sha256,
                "build-files snapshot changed"
            );
            fs::set_permissions(&target, fs::Permissions::from_mode(item.mode))?;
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

    let manifest: Vec<Artifact> = util::read_json(journal)?;
    validate_manifest(&manifest)?;
    // Check every file before deleting any; preserve externally changed inputs.
    for item in &manifest {
        let path = checked_path(work, &item.path)?;
        if path.exists() {
            ensure!(
                fs::metadata(&path)?.is_file() && util::file_digest(&path)? == item.sha256,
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
