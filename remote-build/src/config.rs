// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use clap::Parser;
use serde::Deserialize;
use serde::Serialize;

use crate::util;

#[derive(Clone, Debug, Parser)]
#[command(about = "Build kk projects remotely and finish artifacts locally")]
pub struct Cli {
    /// Profile name, or status / logs / fetch
    pub profile: Option<String>,
    /// Job ID for status / logs / fetch
    pub job_id: Option<String>,
    #[arg(long)]
    pub host: Option<String>,
    #[arg(long)]
    pub local_dir: Option<PathBuf>,
    /// Shared remote storage root; defaults to the remote temporary directory
    #[arg(long)]
    pub remote_dir: Option<PathBuf>,
    #[arg(long)]
    pub build_dir: Option<PathBuf>,
    /// String interpreted by the remote account's shell
    #[arg(long)]
    pub command: Option<String>,
    /// Artifact glob relative to build-dir; repeat to replace the configured list
    #[arg(long)]
    pub artifacts: Vec<String>,
    #[arg(long)]
    pub output_dir: Option<PathBuf>,
    /// String interpreted by the local account's shell after retrieval
    #[arg(long)]
    pub post_command: Option<String>,
    #[arg(long)]
    pub post_dir: Option<PathBuf>,
    /// Remote environment KEY=VALUE; repeat to override individual keys
    #[arg(long, value_name = "KEY=VALUE")]
    pub env: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Fields {
    host: Option<String>,
    local_dir: Option<PathBuf>,
    remote_dir: Option<PathBuf>,
    build_dir: Option<PathBuf>,
    command: Option<String>,
    artifacts: Option<Vec<String>>,
    output_dir: Option<PathBuf>,
    post_command: Option<String>,
    post_dir: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

impl Fields {
    fn overlay(&mut self, other: Self) {
        macro_rules! replace {
            ($($name:ident),*) => {
                $(if other.$name.is_some() {
                    self.$name = other.$name;
                })*
            };
        }
        replace!(
            host,
            local_dir,
            remote_dir,
            build_dir,
            command,
            artifacts,
            output_dir,
            post_command,
            post_dir
        );
        self.env.extend(other.env);
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(default)]
    defaults: Fields,
    #[serde(default)]
    profiles: BTreeMap<String, Fields>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Config {
    pub host: String,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub local_dir: PathBuf,
    pub remote_dir: Option<PathBuf>,
    pub build_dir: PathBuf,
    pub command: String,
    pub artifacts: Vec<String>,
    pub output_dir: PathBuf,
    pub post_command: Option<String>,
    pub post_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub namespace: String,
}

pub fn locate(cwd: &Path) -> Option<PathBuf> {
    let flat = cwd.join("remote-build.toml");
    if flat.exists() {
        return Some(flat);
    }
    let nested = cwd.join("remote-build/config.toml");
    nested.exists().then_some(nested)
}

pub fn state_dir(cwd: &Path) -> PathBuf {
    cwd.join(".remote-build")
}

pub fn ensure_ignored(directory: &Path) -> Result<()> {
    util::private_dir(directory)?;
    let ignore = directory.join(".gitignore");
    if ignore.exists() {
        let text = fs::read_to_string(&ignore)?;
        ensure!(
            text.lines()
                .filter(|line| !line.trim().is_empty() && !line.trim().starts_with('#'))
                .collect::<Vec<_>>()
                == vec!["*"],
            "{} must contain only '*' (comments allowed)",
            ignore.display()
        );
    } else {
        fs::write(ignore, "*\n")?;
    }
    Ok(())
}

pub fn resolve(cli: &Cli, cwd: &Path) -> Result<Config> {
    ensure!(
        cli.job_id.is_none(),
        "unexpected second positional argument"
    );
    let path = locate(cwd);
    let config_dir = path
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or(cwd)
        .to_path_buf();
    let document: Document = if let Some(path) = &path {
        toml::from_str(&fs::read_to_string(path)?)
            .with_context(|| format!("parse {}", path.display()))?
    } else {
        Document::default()
    };
    let mut fields = document.defaults;
    if let Some(profile) = &cli.profile {
        ensure!(
            !["status", "logs", "fetch"].contains(&profile.as_str()),
            "reserved profile name"
        );
        fields.overlay(
            document
                .profiles
                .get(profile)
                .with_context(|| format!("unknown profile {profile:?}"))?
                .clone(),
        );
    }
    for value in [
        &mut fields.local_dir,
        &mut fields.output_dir,
        &mut fields.post_dir,
    ]
    .into_iter()
    .flatten()
    {
        *value = util::absolute(&config_dir, value)?;
    }
    let mut env = BTreeMap::new();
    for value in &cli.env {
        let (key, value) = value.split_once('=').context("--env requires KEY=VALUE")?;
        ensure!(
            !key.is_empty() && !key.contains('\0'),
            "invalid environment key"
        );
        env.insert(key.into(), value.into());
    }
    fields.overlay(Fields {
        host: cli.host.clone(),
        local_dir: cli
            .local_dir
            .as_ref()
            .map(|p| util::absolute(cwd, p))
            .transpose()?,
        remote_dir: cli.remote_dir.clone(),
        build_dir: cli.build_dir.clone(),
        command: cli.command.clone(),
        artifacts: (!cli.artifacts.is_empty()).then(|| cli.artifacts.clone()),
        output_dir: cli
            .output_dir
            .as_ref()
            .map(|p| util::absolute(cwd, p))
            .transpose()?,
        post_command: cli.post_command.clone(),
        post_dir: cli
            .post_dir
            .as_ref()
            .map(|p| util::absolute(cwd, p))
            .transpose()?,
        env,
    });
    let host = fields.host.context("host is required (--host or config)")?;
    util::check_host(&host)?;
    let command = fields
        .command
        .context("command is required (--command or config)")?;
    ensure!(!command.trim().is_empty(), "command is empty");
    let local_dir = fields
        .local_dir
        .unwrap_or_else(|| cwd.to_path_buf())
        .canonicalize()
        .context("local-dir does not exist")?;
    ensure!(local_dir.is_dir(), "local-dir is not a directory");
    if let Some(remote) = &fields.remote_dir {
        ensure!(
            remote.is_absolute(),
            "remote-dir must be an absolute remote path"
        );
    }
    let build_dir = fields.build_dir.unwrap_or_else(|| PathBuf::from("."));
    util::relative(&build_dir)?;
    let artifacts = fields.artifacts.unwrap_or_default();
    crate::artifacts::patterns(&artifacts)?;
    for (key, value) in &fields.env {
        ensure!(
            !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0'),
            "invalid environment entry"
        );
    }
    let state_dir = state_dir(cwd);
    ensure_ignored(&state_dir)?;
    let state_dir = state_dir.canonicalize()?;
    let config_dir = config_dir.canonicalize()?;
    // A configuration instance owns an ID, independently of profile names or directory basenames.
    let identity_path = state_dir.join("identity.json");
    let identity_lock = util::lock_file(&state_dir.join("identity.lock"))?;
    identity_lock.lock()?;
    let identity: String = if identity_path.exists() {
        util::read_json(&identity_path)?
    } else {
        let id = uuid::Uuid::new_v4().to_string();
        util::write_json(&identity_path, &id)?;
        id
    };
    let machine = fs::read_to_string("/etc/machine-id")
        .unwrap_or_else(|_| std::env::var("HOSTNAME").unwrap_or_default());
    let selection = match &cli.profile {
        Some(profile) => profile.clone(),
        None => util::digest(&serde_json::to_vec(&(
            &host,
            &fields.remote_dir,
            &build_dir,
            &command,
            &artifacts,
            &fields.env,
        ))?),
    };
    let namespace = util::digest(&serde_json::to_vec(&(
        identity, machine, &path, selection, &local_dir,
    ))?);
    let output_dir = fields
        .output_dir
        .unwrap_or_else(|| state_dir.join("artifacts").join(&namespace[..16]));
    let output_dir = util::absolute(cwd, &output_dir)?;
    ensure!(
        !local_dir.starts_with(&output_dir) && !config_dir.starts_with(&output_dir),
        "output-dir cannot contain the source or config directory"
    );
    let post_dir = fields.post_dir.unwrap_or_else(|| config_dir.clone());
    if fields
        .post_command
        .as_ref()
        .is_some_and(|command| command.trim().is_empty())
    {
        bail!("post-command is empty");
    }
    Ok(Config {
        host,
        config_dir,
        state_dir,
        local_dir,
        remote_dir: fields.remote_dir,
        build_dir,
        command,
        artifacts,
        output_dir,
        post_command: fields.post_command,
        post_dir,
        env: fields.env,
        namespace,
    })
}
