// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use serde::Deserialize;
use serde::Serialize;

/// A fixed repository revision within the build's relative source layout.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Repository {
    pub path: PathBuf,
    pub key: String,
    pub commit: String,
    pub object_format: String,
    /// The owning repository for a formal submodule; independent repositories have none.
    pub parent: Option<PathBuf>,
    pub url: Option<String>,
    /// Declaration name, independent of its placement path.
    pub submodule_name: Option<String>,
}

/// Local storage from which a captured revision can be transferred without another snapshot.
pub struct Source {
    pub repository: Repository,
    pub store: PathBuf,
    pub root: PathBuf,
}

/// VCS operations supplied by the kk CLI, independently of task and artifact handling.
pub trait SourceBackend {
    fn snapshot(&self, root: &Path, state: &Path) -> Result<Vec<Source>>;
    fn prepare(
        &self,
        repositories: &[Repository],
        pool: &Path,
        work: &Path,
    ) -> Result<Vec<PathBuf>>;
    fn sync_to(&self, source: &Source, host: &str, destination: &Path) -> Result<()>;
    fn checkout(
        &self,
        repositories: &[Repository],
        pool: &Path,
        work: &Path,
    ) -> Result<Vec<String>>;
    fn protected_files(&self, root: &Path) -> Result<Vec<PathBuf>>;
}
