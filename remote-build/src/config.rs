// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use clap::Parser;
use clap::Subcommand;
use serde::Deserialize;
use serde::Serialize;

use crate::util;

#[derive(Clone, Debug, Parser)]
#[command(about = "Build kk projects remotely and finish artifacts locally")]
#[command(args_conflicts_with_subcommands = true, disable_help_subcommand = true)]
#[command(
    after_help = "Use --host and --command for a config-free build, or start with 'kk rbuild \
                  init'."
)]
#[command(after_long_help = r#"Getting started:
  Build without TOML: kk rbuild --no-config --host builder --command 'cargo build'
  Or configure reusable profiles:
  1. Run 'kk rbuild init' to create an annotated kk-rbuild.toml.
  2. Edit host, command and artifacts to match your project and build server.
  3. Run 'kk rbuild debug' (or another configured profile).

Configuration:
  Read kk-rbuild.toml in the current directory, otherwise
  .kk-rbuild/kk-rbuild.toml. Parent directories are not searched.
  Merge order: [defaults], [profiles.<name>], command-line options.
  Artifact and build-files lists replace earlier lists; environment entries merge by key.
  build-files accepts files/directories relative to the TOML file's directory.
  --build-files paths are relative to the invocation directory; repeat to replace the list.
  Uploads preserve relative paths under the remote work root and are cleaned after use.
  env values are literal strings or { prepend = [...], append = [...], separator = ":" }.
  Extensions use the remote worker's inherited value; each key is replaced as a whole.
  host accepts a string or a nonempty string array; the first host is used.
  Profile host lists replace defaults; repeated --host replaces the entire list.
  Without a profile, use [defaults] plus command-line options.
  --no-config skips rbuild TOML discovery and reading; it conflicts with PROFILE.
  --env KEY=VALUE sets literal text; --env-extend 'KEY={prepend=["/opt/bin"]}'
  accepts prepend, append and separator, just like TOML environment tables.
  Repeated keys within either option use the last value; using both for one key is an error.

  Other local paths in TOML and CLI options are relative to the invocation directory,
  regardless of the config location. build-dir is relative to the remote source
  layout; artifacts are relative to build-dir. Remote directory options must be absolute.
  remote-dir defaults to remote TMPDIR, then the system temporary directory.
  Repositories default to <remote-dir>/kk-repo/<clone-name>. Work defaults to
  <remote-dir>/kk-work/<clone-name> when local-dir is a repository, otherwise
  <remote-dir>/kk-work with the local relative layout preserved.
  remote-repo-dir is an exact repository path for one independent repository,
  or a flat parent directory for multiple repositories. remote-work-dir is always
  the exact work root. Existing work repositories reuse their own storage.
  The general kk --config and --config-file options do not set build settings.

Examples:
  kk rbuild release --command './build.sh release --offline'
  kk rbuild --no-config --host builder --command 'cargo build --release' \
    --artifacts 'target/release/my-app'
  kk rbuild status <job-id>
  kk rbuild logs <job-id>
  kk rbuild fetch <job-id>

Run job commands from the original invocation directory. They use saved job
settings and do not accept build overrides. Use explicit build for profiles
whose names match subcommands, for example kk rbuild build list. Both hosts need Linux or macOS, compatible kk and OpenSSH;
the build toolchain must be available to the remote noninteractive shell."#)]
pub struct Cli {
    #[arg(long, hide = true)]
    pub internal_rpc: bool,
    #[command(subcommand)]
    pub action: Option<Action>,
    /// Build profile name
    pub profile: Option<String>,
    /// Skip rbuild TOML discovery and reading; use only command-line build settings
    #[arg(long, conflicts_with = "profile")]
    pub no_config: bool,
    /// SSH alias or user@host; repeat to replace the host list (first host is used)
    #[arg(long)]
    pub host: Vec<String>,
    /// Source root containing kk repositories; defaults to the invocation directory
    #[arg(long)]
    pub local_dir: Option<PathBuf>,
    /// Absolute remote storage root; defaults to remote TMPDIR, then system temp
    #[arg(long)]
    pub remote_dir: Option<PathBuf>,
    /// Override <remote-dir>/kk-repo/<clone-name>; exact repo for one, flat parent for multiple repos
    #[arg(long)]
    pub remote_repo_dir: Option<PathBuf>,
    /// Exact remote work root; defaults to <remote-dir>/kk-work[/<repository-name>]
    #[arg(long)]
    pub remote_work_dir: Option<PathBuf>,
    /// Build directory relative to the remote source layout; defaults to '.'
    #[arg(long)]
    pub build_dir: Option<PathBuf>,
    /// Required build command, interpreted by the remote account's shell
    #[arg(long)]
    pub command: Option<String>,
    /// Extra file/directory relative to the invocation directory; repeat to replace the list
    #[arg(long)]
    pub build_files: Vec<PathBuf>,
    /// Artifact glob relative to build-dir; each must match; repeat to replace the list
    #[arg(long)]
    pub artifacts: Vec<String>,
    /// Local artifact destination; defaults to .kk-rbuild/artifacts/<profile> (default when omitted)
    #[arg(long)]
    pub output_dir: Option<PathBuf>,
    /// String interpreted by the local account's shell after retrieval
    #[arg(long)]
    pub post_command: Option<String>,
    /// Local postprocessing directory; defaults to the invocation directory
    #[arg(long)]
    pub post_dir: Option<PathBuf>,
    /// Remote environment KEY=VALUE; repeat to override individual keys
    #[arg(long, value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// Extend remote environment using KEY={prepend=[...],append=[...],separator=":"}
    #[arg(long, value_name = "KEY=TABLE")]
    pub env_extend: Vec<String>,
}

#[derive(Clone, Debug, clap::Args)]
pub struct BuildArgs {
    /// Build profile name
    pub profile: Option<String>,
    /// Skip rbuild TOML discovery and reading; use only command-line build settings
    #[arg(long, conflicts_with = "profile")]
    pub no_config: bool,
    /// SSH alias or user@host; repeat to replace the host list (first host is used)
    #[arg(long)]
    pub host: Vec<String>,
    /// Source root containing kk repositories; defaults to the invocation directory
    #[arg(long)]
    pub local_dir: Option<PathBuf>,
    /// Absolute remote storage root; defaults to remote TMPDIR, then system temp
    #[arg(long)]
    pub remote_dir: Option<PathBuf>,
    /// Override <remote-dir>/kk-repo/<clone-name>; exact repo for one, flat parent for multiple repos
    #[arg(long)]
    pub remote_repo_dir: Option<PathBuf>,
    /// Exact remote work root; defaults to <remote-dir>/kk-work[/<repository-name>]
    #[arg(long)]
    pub remote_work_dir: Option<PathBuf>,
    /// Build directory relative to the remote source layout; defaults to '.'
    #[arg(long)]
    pub build_dir: Option<PathBuf>,
    /// Required build command, interpreted by the remote account's shell
    #[arg(long)]
    pub command: Option<String>,
    /// Extra file/directory relative to the invocation directory; repeat to replace the list
    #[arg(long)]
    pub build_files: Vec<PathBuf>,
    /// Artifact glob relative to build-dir; each must match; repeat to replace the list
    #[arg(long)]
    pub artifacts: Vec<String>,
    /// Local artifact destination; defaults to .kk-rbuild/artifacts/<profile> (default when omitted)
    #[arg(long)]
    pub output_dir: Option<PathBuf>,
    /// String interpreted by the local account's shell after retrieval
    #[arg(long)]
    pub post_command: Option<String>,
    /// Local postprocessing directory; defaults to the invocation directory
    #[arg(long)]
    pub post_dir: Option<PathBuf>,
    /// Remote environment KEY=VALUE; repeat to override individual keys
    #[arg(long, value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// Extend remote environment using KEY={prepend=[...],append=[...],separator=":"}
    #[arg(long, value_name = "KEY=TABLE")]
    pub env_extend: Vec<String>,
}

impl BuildArgs {
    pub fn as_cli(&self) -> Cli {
        Cli {
            internal_rpc: false,
            action: None,
            profile: self.profile.clone(),
            no_config: self.no_config,
            host: self.host.clone(),
            local_dir: self.local_dir.clone(),
            remote_dir: self.remote_dir.clone(),
            remote_repo_dir: self.remote_repo_dir.clone(),
            remote_work_dir: self.remote_work_dir.clone(),
            build_dir: self.build_dir.clone(),
            command: self.command.clone(),
            build_files: self.build_files.clone(),
            artifacts: self.artifacts.clone(),
            output_dir: self.output_dir.clone(),
            post_command: self.post_command.clone(),
            post_dir: self.post_dir.clone(),
            env: self.env.clone(),
            env_extend: self.env_extend.clone(),
        }
    }
}

#[derive(Clone, Debug, Subcommand)]
pub enum Action {
    /// Run a remote build (the build keyword may be omitted)
    Build(Box<BuildArgs>),
    /// Create an annotated kk-rbuild.toml in the current directory
    ///
    /// Includes every build setting and debug/release profile examples. Edit the
    /// host, command and artifacts before running 'kk rbuild debug'.
    ///
    /// Refuses to overwrite a config at either kk-rbuild.toml or
    /// .kk-rbuild/kk-rbuild.toml. Does not require a repository, connect to
    /// SSH or create runtime state. You may move the file into .kk-rbuild/
    /// without changing its local relative paths.
    Init,
    /// List build profiles, hosts and their current CPU and memory usage
    List,
    /// Show the status of a previously submitted job
    Status {
        /// Job ID printed when the build was submitted
        job_id: String,
    },
    /// Show the logs of a previously submitted job
    Logs {
        /// Job ID printed when the build was submitted
        job_id: String,
    },
    /// Retrieve a job's artifacts without rebuilding
    Fetch {
        /// Job ID printed when the build was submitted
        job_id: String,
    },
}

const TEMPLATE: &str = include_str!("../templates/kk-rbuild.toml");

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum EnvValue {
    Set(String),
    Extend(EnvExtension),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EnvExtension {
    #[serde(default)]
    pub prepend: Vec<String>,
    #[serde(default)]
    pub append: Vec<String>,
    #[serde(default = "environment_separator")]
    pub separator: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentExtensionArgument {
    value: EnvExtension,
}

fn environment_separator() -> String {
    ":".into()
}

impl EnvValue {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Set(value) => ensure!(!value.contains('\0'), "invalid environment value"),
            Self::Extend(extension) => {
                ensure!(
                    !extension.separator.contains('\0')
                        && extension
                            .prepend
                            .iter()
                            .chain(&extension.append)
                            .all(|part| !part.is_empty() && !part.contains('\0')),
                    "invalid environment extension"
                );
            }
        }

        Ok(())
    }

    pub fn resolve(&self, inherited: Option<&OsStr>) -> OsString {
        match self {
            Self::Set(value) => value.into(),
            Self::Extend(extension) => {
                let parts = extension
                    .prepend
                    .iter()
                    .map(OsStr::new)
                    .chain(inherited.filter(|value| !value.is_empty()))
                    .chain(extension.append.iter().map(OsStr::new));
                let mut result = OsString::new();
                for (index, part) in parts.enumerate() {
                    if index > 0 {
                        result.push(&extension.separator);
                    }

                    result.push(part);
                }

                result
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum Hosts {
    One(String),
    Many(Vec<String>),
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Fields {
    host: Option<Hosts>,
    local_dir: Option<PathBuf>,
    remote_dir: Option<PathBuf>,
    remote_repo_dir: Option<PathBuf>,
    remote_work_dir: Option<PathBuf>,
    build_dir: Option<PathBuf>,
    command: Option<String>,
    build_files: Option<Vec<PathBuf>>,
    artifacts: Option<Vec<String>>,
    output_dir: Option<PathBuf>,
    post_command: Option<String>,
    post_dir: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, EnvValue>,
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
            remote_repo_dir,
            remote_work_dir,
            build_dir,
            command,
            build_files,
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

/// Read-only choices for the TUI. Paths are resolved only when a build starts.
#[derive(Clone, Debug)]
pub struct BuildProfile {
    pub name: Option<String>,
    pub hosts: Vec<String>,
}

pub fn build_profiles(cwd: &Path) -> Result<Vec<BuildProfile>> {
    let path = locate(cwd)?.context("No remote-build configuration; run 'kk rbuild init'")?;
    let document: Document = toml::from_str(&fs::read_to_string(&path)?)
        .with_context(|| format!("parse {}", path.display()))?;
    let profiles = if document.profiles.is_empty() {
        vec![(None, document.defaults)]
    } else {
        document
            .profiles
            .into_iter()
            .map(|(name, profile)| {
                let mut fields = document.defaults.clone();
                fields.overlay(profile);
                (Some(name), fields)
            })
            .collect()
    };

    profiles
        .into_iter()
        .map(|(name, fields)| {
            let hosts = match fields
                .host
                .context("host is required in build configuration")?
            {
                Hosts::One(host) => vec![host],
                Hosts::Many(hosts) => hosts,
            };
            ensure!(!hosts.is_empty(), "host array must not be empty");
            for host in &hosts {
                util::check_host(host)?;
            }

            Ok(BuildProfile { name, hosts })
        })
        .collect()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Config {
    pub host: String,
    #[serde(default)]
    pub hosts: Vec<String>,
    /// Base for build-files: the TOML directory, or invocation directory for CLI inputs.
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub local_dir: PathBuf,
    pub remote_dir: Option<PathBuf>,
    #[serde(default)]
    pub remote_repo_dir: Option<PathBuf>,
    #[serde(default)]
    pub remote_work_dir: Option<PathBuf>,
    pub build_dir: PathBuf,
    pub command: String,
    #[serde(default)]
    pub build_files: Vec<PathBuf>,
    pub artifacts: Vec<String>,
    pub output_dir: PathBuf,
    #[serde(default)]
    pub artifact_slot: PathBuf,
    pub post_command: Option<String>,
    pub post_dir: PathBuf,
    pub env: BTreeMap<String, EnvValue>,
    pub namespace: String,
}

pub fn locate(cwd: &Path) -> Result<Option<PathBuf>> {
    for name in ["kk-rbuild.toml", ".kk-rbuild/kk-rbuild.toml"] {
        let path = cwd.join(name);
        match path.symlink_metadata() {
            Ok(_) => return Ok(Some(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", path.display()));
            }
        }
    }
    Ok(None)
}

pub fn init(cwd: &Path) -> Result<PathBuf> {
    if let Some(path) = locate(cwd)? {
        bail!("configuration already exists: {}", path.display());
    }
    let path = cwd.join("kk-rbuild.toml");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| {
            format!(
                "create {} without overwriting an existing file",
                path.display()
            )
        })?;
    file.write_all(TEMPLATE.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

pub fn state_dir(cwd: &Path) -> PathBuf {
    cwd.join(".kk-rbuild")
}

pub fn ensure_ignored(directory: &Path) -> Result<()> {
    util::private_dir(directory)?;
    let ignore = directory.join(".gitignore");
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&ignore)
    {
        Ok(mut file) => file.write_all(b"*\n")?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", ignore.display())),
    }
    Ok(())
}

pub fn resolve(cli: &Cli, cwd: &Path) -> Result<Config> {
    ensure!(
        !cli.no_config || cli.profile.is_none(),
        "--no-config cannot be used with a profile"
    );
    let path = if cli.no_config { None } else { locate(cwd)? };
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
        *value = util::absolute(cwd, value)?;
    }
    let mut env = BTreeMap::new();
    for value in &cli.env {
        let (key, value) = value.split_once('=').context("--env requires KEY=VALUE")?;
        ensure!(
            !key.is_empty() && !key.contains('\0'),
            "invalid environment key"
        );
        env.insert(key.into(), EnvValue::Set(value.into()));
    }
    let literal_keys = env.keys().cloned().collect::<BTreeSet<String>>();
    for value in &cli.env_extend {
        let (key, value) = value
            .split_once('=')
            .context("--env-extend requires KEY=TABLE")?;
        ensure!(
            !key.is_empty() && !key.contains('\0'),
            "invalid environment key"
        );
        ensure!(
            !literal_keys.contains(key),
            "environment key {key:?} cannot use both --env and --env-extend"
        );
        let extension = toml::from_str::<EnvironmentExtensionArgument>(&format!("value = {value}"))
            .with_context(|| format!("invalid --env-extend for {key:?}"))?;
        env.insert(key.into(), EnvValue::Extend(extension.value));
    }
    fields.overlay(Fields {
        host: (!cli.host.is_empty()).then(|| Hosts::Many(cli.host.clone())),
        local_dir: cli
            .local_dir
            .as_ref()
            .map(|p| util::absolute(cwd, p))
            .transpose()?,
        remote_dir: cli.remote_dir.clone(),
        remote_repo_dir: cli.remote_repo_dir.clone(),
        remote_work_dir: cli.remote_work_dir.clone(),
        build_dir: cli.build_dir.clone(),
        command: cli.command.clone(),
        build_files: (!cli.build_files.is_empty()).then(|| cli.build_files.clone()),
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
    let hosts = match fields.host.context("host is required (--host or config)")? {
        Hosts::One(host) => vec![host],
        Hosts::Many(hosts) => hosts,
    };
    let host = hosts
        .first()
        .context("host array must not be empty")?
        .clone();
    for host in &hosts {
        util::check_host(host)?;
    }
    let command = fields
        .command
        .context("command is required (--command or config)")?;
    ensure!(!command.trim().is_empty(), "command is empty");
    let build_files = fields.build_files.unwrap_or_default();
    for path in &build_files {
        crate::build_files::validate_path(path)?;
    }
    let local_dir = fields
        .local_dir
        .unwrap_or_else(|| cwd.to_path_buf())
        .canonicalize()
        .context("local-dir does not exist")?;
    ensure!(local_dir.is_dir(), "local-dir is not a directory");
    let build_dir = fields.build_dir.unwrap_or_else(|| PathBuf::from("."));
    util::relative(&build_dir)?;
    let artifacts = fields.artifacts.unwrap_or_default();
    crate::artifacts::patterns(&artifacts)?;
    for (key, value) in &fields.env {
        ensure!(
            !key.is_empty() && !key.contains(['=', '\0']),
            "invalid environment entry"
        );
        value
            .validate()
            .with_context(|| format!("environment {key}"))?;
    }
    let state_dir = state_dir(cwd);
    ensure_ignored(&state_dir)?;
    let state_dir = state_dir.canonicalize()?;
    let config_dir = config_dir.canonicalize()?;
    let build_files_dir = if cli.build_files.is_empty() {
        config_dir.clone()
    } else {
        cwd.canonicalize()?
    };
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
    let profile = cli.profile.as_deref().unwrap_or("default");
    ensure!(
        !profile.is_empty()
            && profile != "."
            && profile != ".."
            && !profile.contains(['/', '\\', '\0']),
        "profile must be a single directory name"
    );
    let namespace = util::digest(&serde_json::to_vec(&(
        identity, machine, &path, profile, &local_dir,
    ))?);
    let project = local_dir
        .file_name()
        .context("source has no directory name")?;
    let artifact_slot = PathBuf::from(project).join(profile);
    let output_dir = fields
        .output_dir
        .unwrap_or_else(|| state_dir.join("artifacts").join(profile));
    let output_dir = util::absolute(cwd, &output_dir)?;
    ensure!(
        !local_dir.starts_with(&output_dir)
            && !config_dir.starts_with(&output_dir)
            && !build_files_dir.starts_with(&output_dir),
        "output-dir cannot contain the source, config or build-files directory"
    );
    let post_dir = fields.post_dir.unwrap_or_else(|| cwd.to_path_buf());
    if fields
        .post_command
        .as_ref()
        .is_some_and(|command| command.trim().is_empty())
    {
        bail!("post-command is empty");
    }
    Ok(Config {
        host,
        hosts,
        config_dir: build_files_dir,
        state_dir,
        local_dir,
        remote_dir: fields.remote_dir,
        remote_repo_dir: fields.remote_repo_dir,
        remote_work_dir: fields.remote_work_dir,
        build_dir,
        command,
        build_files,
        artifacts,
        output_dir,
        artifact_slot,
        post_command: fields.post_command,
        post_dir,
        env: fields.env,
        namespace,
    })
}
