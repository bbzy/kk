// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::io::BufRead;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;

use crate::artifacts::Artifact;
use crate::source::Repository;
use crate::source::RepositoryTarget;

// Version 10 requires materializing the owner's exact managed-module selection.
// Older peers ignore that descriptor field and can build with missing sources.
pub const VERSION: u32 = 10;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Task {
    pub id: String,
    pub namespace: String,
    #[serde(default)]
    pub artifact_slot: PathBuf,
    pub remote_dir: Option<PathBuf>,
    #[serde(default)]
    pub remote_repo_dir: Option<PathBuf>,
    #[serde(default)]
    pub remote_work_dir: Option<PathBuf>,
    pub build_dir: PathBuf,
    pub command: String,
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub build_files: Vec<Artifact>,
    pub env: BTreeMap<String, crate::config::EnvValue>,
    pub repositories: Vec<Repository>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RemotePhase {
    Queued,
    Syncing,
    Running,
    Succeeded,
    Failed,
    Interrupted,
}

impl RemotePhase {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Interrupted)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RemoteJob {
    pub task: Task,
    pub work_dir: PathBuf,
    pub pool_dir: PathBuf,
    #[serde(default)]
    pub targets: Vec<RepositoryTarget>,
    pub phase: RemotePhase,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub manifest: Vec<Artifact>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Resources,
    Prepare { task: Box<Task> },
    Start,
    Status { id: String },
    Logs { id: String, offset: u64 },
    Artifacts { id: String },
    Artifact { id: String, index: usize },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Response {
    Resources {
        resources: crate::resources::HostResources,
    },
    Hello {
        version: u32,
        platform: String,
    },
    Prepared {
        destinations: Vec<PathBuf>,
        missing_build_files: Vec<usize>,
    },
    Existing {
        phase: RemotePhase,
    },
    Started,
    Status {
        phase: RemotePhase,
        exit_code: Option<i32>,
        error: Option<String>,
    },
    Logs {
        data: String,
        offset: u64,
        terminal: bool,
    },
    Artifacts {
        directory: PathBuf,
        manifest: Vec<Artifact>,
    },
    Artifact {
        size: u64,
    },
    Error {
        message: String,
    },
}

pub fn receive<T: serde::de::DeserializeOwned>(reader: &mut impl BufRead) -> Result<T> {
    let mut data = Vec::new();
    std::io::Read::take(&mut *reader, 4 * 1024 * 1024 + 1).read_until(b'\n', &mut data)?;
    ensure!(!data.is_empty(), "connection closed before response");
    ensure!(
        data.len() <= 4 * 1024 * 1024 && data.ends_with(b"\n"),
        "invalid or oversized protocol message"
    );
    serde_json::from_slice(&data).context(
        "invalid remote-build protocol response (check remote kk version and shell startup output)",
    )
}

pub fn send(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
