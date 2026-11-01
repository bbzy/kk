// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use globset::GlobBuilder;
use globset::GlobSet;
use globset::GlobSetBuilder;
use serde::Deserialize;
use serde::Serialize;
use walkdir::WalkDir;

use crate::util;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
    pub mode: u32,
}

pub fn patterns(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        ensure!(!pattern.is_empty(), "empty artifact pattern");
        util::relative(Path::new(pattern))?;
        builder.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .context("invalid artifact glob")?,
        );
    }
    Ok(builder.build()?)
}

fn matches(root: &Path, rules: &[String], required: bool) -> Result<Vec<PathBuf>> {
    let set = patterns(rules)?;
    let mut matched = vec![false; rules.len()];
    let mut result = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            ![".kk", ".git", ".jj"]
                .iter()
                .any(|name| entry.file_name() == *name)
        })
    {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let relative = entry.path().strip_prefix(root)?;
        let hits = set.matches(relative);
        if hits.is_empty() {
            continue;
        }
        ensure!(
            entry.file_type().is_file(),
            "artifact must be a regular file: {}",
            entry.path().display()
        );
        for index in hits {
            matched[index] = true;
        }
        result.push(relative.to_path_buf());
    }
    if required {
        for (pattern, found) in rules.iter().zip(matched) {
            ensure!(found, "artifact pattern matched no files: {pattern}");
        }
    }
    result.sort();
    Ok(result)
}

pub fn clean(
    backend: &impl crate::SourceBackend,
    build: &Path,
    work: &Path,
    rules: &[String],
) -> Result<()> {
    let files = matches(build, rules, false)?;
    let protected = backend.protected_files(work)?;
    for path in &files {
        ensure!(
            !protected.contains(&build.join(path)),
            "artifact rule matches tracked source: {}",
            path.display()
        );
    }
    for path in files {
        fs::remove_file(build.join(path))?;
    }
    Ok(())
}

pub fn archive(build: &Path, destination: &Path, rules: &[String]) -> Result<Vec<Artifact>> {
    let files = matches(build, rules, true)?;
    util::private_dir(destination)?;
    let mut result = Vec::new();
    for path in files {
        let source = build.join(&path);
        let checksum = util::file_digest(&source)?;
        let metadata = fs::metadata(&source)?;
        let target = destination.join(&path);
        fs::create_dir_all(target.parent().context("artifact has no parent")?)?;
        fs::copy(&source, &target)?;
        ensure!(
            util::file_digest(&target)? == checksum && util::file_digest(&source)? == checksum,
            "artifact changed during archiving: {}",
            path.display()
        );
        result.push(Artifact {
            path,
            sha256: checksum,
            size: metadata.len(),
            mode: metadata.permissions().mode() & 0o777,
        });
    }
    Ok(result)
}

/// Receive one length-delimited file without buffering its contents in memory.
pub fn receive_file(root: &Path, item: &Artifact, input: &mut impl std::io::Read) -> Result<()> {
    util::relative(&item.path)?;
    ensure!(
        !item.path.as_os_str().is_empty() && item.path != Path::new(".kk-remote-build-output.json"),
        "invalid artifact path"
    );
    let path = util::contained(root, &item.path)?;
    fs::create_dir_all(path.parent().context("artifact has no parent")?)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let copied = std::io::copy(&mut std::io::Read::take(input, item.size), &mut file)?;
    ensure!(copied == item.size, "artifact download truncated");
    file.sync_all()?;
    ensure!(
        util::file_digest(&path)? == item.sha256,
        "artifact checksum mismatch"
    );
    Ok(())
}

pub fn verify(root: &Path, manifest: &[Artifact]) -> Result<()> {
    verify_tree(root, manifest, false)
}

fn verify_tree(root: &Path, manifest: &[Artifact], owned: bool) -> Result<()> {
    let mut expected = BTreeSet::new();
    if owned {
        expected.insert(PathBuf::from(".kk-remote-build-output.json"));
    }
    for file in manifest {
        util::relative(&file.path)?;
        ensure!(
            !file.path.as_os_str().is_empty()
                && file.path != Path::new(".kk-remote-build-output.json"),
            "invalid artifact path"
        );
        ensure!(
            expected.insert(file.path.clone()),
            "duplicate artifact path"
        );
        let path = util::contained(root, &file.path)?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_file()
                && metadata.len() == file.size
                && util::file_digest(&path)? == file.sha256,
            "artifact verification failed: {}",
            file.path.display()
        );
    }
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry?;
        ensure!(
            !entry.file_type().is_symlink(),
            "symlink in downloaded artifacts"
        );
        if entry.file_type().is_file() {
            ensure!(
                expected.contains(entry.path().strip_prefix(root)?),
                "unexpected downloaded file: {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct OutputOwner {
    namespace: String,
    job_id: String,
}

pub fn published(output: &Path, namespace: &str, job: &str) -> bool {
    util::read_json::<OutputOwner>(&output.join(".kk-remote-build-output.json"))
        .is_ok_and(|owner| owner.namespace == namespace && owner.job_id == job)
}

pub fn verify_published(
    output: &Path,
    manifest: &[Artifact],
    namespace: &str,
    job: &str,
) -> Result<()> {
    ensure!(
        published(output, namespace, job),
        "artifacts for this job have been replaced by a newer build"
    );
    verify_tree(output, manifest, true)
}

pub fn publish(
    received: &Path,
    output: &Path,
    manifest: &[Artifact],
    namespace: &str,
    job_id: &str,
) -> Result<()> {
    verify(received, manifest)?;
    let parent = output.parent().context("output-dir has no parent")?;
    fs::create_dir_all(parent)?;
    let staging = parent.join(format!(
        ".kk-remote-build-publish-{}",
        uuid::Uuid::new_v4().simple()
    ));
    util::private_dir(&staging)?;
    let result = (|| -> Result<()> {
        for item in manifest {
            let target = staging.join(&item.path);
            fs::create_dir_all(target.parent().context("artifact has no parent")?)?;
            fs::copy(received.join(&item.path), &target)?;
            fs::set_permissions(&target, fs::Permissions::from_mode(item.mode & 0o777))?;
        }
        util::write_json(
            &staging.join(".kk-remote-build-output.json"),
            &OutputOwner {
                namespace: namespace.into(),
                job_id: job_id.into(),
            },
        )?;
        if output.exists() {
            ensure!(
                !fs::symlink_metadata(output)?.file_type().is_symlink(),
                "output-dir cannot be a symlink"
            );
            if fs::read_dir(output)?.next().is_none() {
                fs::rename(&staging, output)?;
                return Ok(());
            }
            let owner: OutputOwner = util::read_json(&output.join(".kk-remote-build-output.json"))
                .context(
                    "refusing to replace an output-dir not owned by kk remote-build; select an \
                     empty/new path",
                )?;
            ensure!(
                owner.namespace == namespace,
                "output-dir belongs to another configuration"
            );
            for entry in WalkDir::new(output).follow_links(false) {
                let entry = entry?;
                ensure!(
                    ![".kk", ".git", ".jj"]
                        .iter()
                        .any(|name| entry.file_name() == *name),
                    "repository metadata found in output-dir"
                );
            }
            let previous = parent.join(format!(
                ".kk-remote-build-previous-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::rename(output, &previous)?;
            if let Err(error) = fs::rename(&staging, output) {
                fs::rename(&previous, output)?;
                return Err(error.into());
            }
            fs::remove_dir_all(previous)?;
        } else {
            fs::rename(&staging, output)?;
        }
        Ok(())
    })();
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    result
}
