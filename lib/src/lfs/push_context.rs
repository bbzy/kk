// Copyright 2026 The kk Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! A bounded Git view for the external LFS client, built from known push state.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use crate::backend::CommitId;
use crate::git_backend::GitBackend;
use crate::git_subprocess::GitSubprocessContext;
use crate::object_id::ObjectId as _;
use crate::ref_name::RemoteName;
use crate::repo::Repo;

fn quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
            .replace('\u{8}', "\\b")
    )
}

pub(super) fn prepare(
    context: &GitSubprocessContext,
    backend: &GitBackend,
    directory: &Path,
    before: Option<&CommitId>,
    repo: &dyn Repo,
    remote: &RemoteName,
) -> io::Result<GitSubprocessContext> {
    // Resolve includes and includeIf against the real repository before moving
    // execution. Keep duplicate values and ordering (credentials, transfer agents).
    let output = context
        .create_command()
        .arg("--work-tree")
        .arg(directory)
        .args(["config", "--null", "--list", "--includes"])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let mut config = String::new();
    let mut storage = backend.git_repo_path().join("lfs");
    let mut storage_setting = std::path::PathBuf::from("lfs");
    for record in text.split_terminator('\0') {
        let (key, value) = record
            .split_once('\n')
            .map_or((record, None), |(k, v)| (k, Some(v)));
        if key == "include.path" || key.starts_with("includeif.") && key.ends_with(".path") {
            continue;
        }
        let (section, rest) = key
            .split_once('.')
            .ok_or_else(|| io::Error::other("Invalid Git config key"))?;
        let name = if let Some((subsection, name)) = rest.rsplit_once('.') {
            writeln!(config, "[{section} {}]", quote(subsection)).unwrap();
            name
        } else {
            writeln!(config, "[{section}]").unwrap();
            rest
        };
        if key == "lfs.storage"
            && let Some(value) = value
        {
            storage = backend.git_repo_path().join(value);
            storage_setting = std::path::PathBuf::from(value);
        }
        config.push_str(name);
        if let Some(value) = value {
            write!(config, " = {}", quote(value)).unwrap();
        }
        config.push('\n');
    }
    let mut git_dir = directory.join("git");
    // Keep parent-relative cache paths inside the owned temporary directory.
    for component in storage_setting.components() {
        if matches!(component, std::path::Component::ParentDir) {
            git_dir.push("root");
        }
    }
    fs::create_dir_all(git_dir.join("objects/info"))?;
    fs::create_dir_all(git_dir.join("refs/heads"))?;
    let object_path = backend.git_repo_path().join("objects");
    let object_path = object_path
        .to_str()
        .ok_or_else(|| io::Error::other("Git object path is not UTF-8"))?;
    fs::write(
        git_dir.join("objects/info/alternates"),
        format!("{object_path}\n"),
    )?;
    let head = fs::read(backend.git_repo_path().join("HEAD"))?;
    fs::write(git_dir.join("HEAD"), head)?;
    match fs::read(backend.git_repo_path().join("shallow")) {
        Ok(bytes) => fs::write(git_dir.join("shallow"), bytes)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    if let Some(before) = before {
        fs::write(
            git_dir.join("refs/heads/kk-lfs-base"),
            format!("{}\n", before.hex()),
        )?;
    }
    // These are the authoritative kk remote records, not a scan of Git refs.
    let mut refs = Vec::new();
    for (name, reference) in repo.view().remote_bookmarks(remote) {
        if let Some(id) = reference.target.as_normal() {
            refs.push((
                format!("refs/remotes/{}/{}", remote.as_str(), name.as_str()),
                id.hex(),
            ));
        }
    }
    tracing::debug!(
        remote_refs = refs.len(),
        "using recorded LFS reference state"
    );
    refs.sort_unstable();
    let mut packed = String::from("# pack-refs with: sorted\n");
    for (name, id) in refs {
        writeln!(packed, "{id} {name}").unwrap();
    }
    fs::write(git_dir.join("packed-refs"), packed)?;
    fs::write(directory.join("empty-gitconfig"), b"")?;
    if !storage_setting.is_absolute() {
        let link = git_dir.join(&storage_setting);
        fs::create_dir_all(link.parent().unwrap())?;
        crate::file_util::symlink_dir(&storage, link)?;
    }
    fs::write(git_dir.join("config"), config)?;
    Ok(context.at_git_dir(git_dir))
}
