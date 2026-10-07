// Copyright 2025 The Jujutsu Authors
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

use std::io;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::LazyLock;
use std::thread;

use bstr::BStr;
use bstr::ByteSlice as _;
use itertools::Itertools as _;
use jj_core::merge::Diff;
use jj_core::progress::Progress;
use jj_core::progress::Task;
use jj_core::progress::TerminalSuspension;
use jj_core::ref_name::GitRefNameBuf;
use jj_core::ref_name::RefNameBuf;
use jj_core::ref_name::RemoteName;
use jj_git_backend::git_backend::GitBackend;
use jj_local_util::subprocess_util::suppress_console_window;
use regex::bytes::Regex;
use thiserror::Error;

use crate::git::GitFetchDepth;
use crate::git::GitPushOptions;
use crate::git::GitPushStats;
use crate::git::GitRemoteHead;
use crate::git::GitSubprocessOptions;
use crate::git::NegativeRefSpec;
use crate::git::RefSpec;
use crate::git::RefToPush;

// * 2.29.0 introduced `git fetch --no-write-fetch-head`
// * 2.40 still receives security patches (latest one was in Jan/2025)
// * 2.41.0 introduced `git fetch --porcelain`
// * 2.42.0 introduced `git worktree add --orphan`
// If bumped, please update ../../docs/install-and-setup.md
const MINIMUM_GIT_VERSION: &str = "2.42.0";

/// Error originating by a Git subprocess
#[derive(Error, Debug)]
pub enum GitSubprocessError {
    #[error("Could not find repository at '{0}'")]
    NoSuchRepository(String),
    #[error("Could not execute the git process, found in the OS path '{path}'")]
    SpawnInPath {
        path: PathBuf,
        #[source]
        error: std::io::Error,
    },
    #[error("Could not execute git process at specified path '{path}'")]
    Spawn {
        path: PathBuf,
        #[source]
        error: std::io::Error,
    },
    #[error("Failed to wait for the git process")]
    Wait(std::io::Error),
    #[error(
        "Git does not recognize required option: {0} (note: kk requires git >= \
         {MINIMUM_GIT_VERSION})"
    )]
    UnsupportedGitOption(String),
    #[error("The remote repository uses a different object format")]
    ObjectFormatMismatch,
    #[error("Git process failed: {0}")]
    External(String),
}

/// Context for creating Git subprocesses
pub(crate) struct GitSubprocessContext {
    git_dir: PathBuf,
    options: GitSubprocessOptions,
    quarantined: bool,
}

impl GitSubprocessContext {
    pub(crate) fn new(git_dir: impl Into<PathBuf>, options: GitSubprocessOptions) -> Self {
        Self {
            git_dir: git_dir.into(),
            options,
            quarantined: false,
        }
    }

    pub(crate) fn from_git_backend(
        git_backend: &GitBackend,
        options: GitSubprocessOptions,
    ) -> Self {
        Self::new(git_backend.git_repo_path(), options)
    }

    /// Create the Git command
    pub(crate) fn create_command(&self) -> Command {
        let mut git_cmd = self.base_command();

        // TODO: here we are passing the full path to the git_dir, which can lead to UNC
        // bugs in Windows. The ideal way to do this is to pass the workspace
        // root to Command::current_dir and then pass a relative path to the git
        // dir
        git_cmd.arg("--git-dir").arg(&self.git_dir);
        if self.quarantined {
            // The effective config already includes global and command scopes,
            // with conditional includes evaluated at the original git-dir.
            git_cmd
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env("GIT_CONFIG_COUNT", "0")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_SHALLOW_FILE");
        }
        git_cmd
    }

    fn base_command(&self) -> Command {
        let mut git_cmd = Command::new(&self.options.executable_path);
        suppress_console_window(&mut git_cmd);
        git_cmd
            // The gitconfig-controlled automated spawning of the macOS `fsmonitor--daemon`
            // can cause strange behavior with certain subprocess operations.
            // For example: https://github.com/jj-vcs/jj/issues/6440.
            //
            // Nothing we're doing in `kk` interacts with this daemon, so we force the
            // config to be false for subprocess operations in order to avoid these
            // interactions.
            //
            .args(["-c", "core.fsmonitor=false"])
            .args(["-c", "core.logAllRefUpdates=false"])
            // Avoids an error message when fetching repos with submodules if
            // user has `submodule.recurse` configured to true in their Git
            // config (#7565).
            .args(["-c", "submodule.recurse=false"])
            // Disable translation so we can parse the output. We don't set
            // LC_ALL=C because it would change the encoding. Also note that
            // "C.UTF-8" locale isn't always available.
            .env_remove("LC_ALL")
            .env_remove("LANGUAGE")
            .env("LC_MESSAGES", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::piped());

        git_cmd.envs(&self.options.environment);

        git_cmd
    }

    pub(crate) fn at_git_dir(&self, git_dir: PathBuf) -> Self {
        Self::new(git_dir, self.options.clone())
    }

    /// Materializes the effective configuration in a quarantined Git directory.
    /// Includes are resolved at the source so relative paths keep their meaning.
    pub(crate) fn quarantine(&self, git_dir: &std::path::Path) -> Result<Self, GitSubprocessError> {
        // The flattened configuration may contain credentials. Restrict access
        // before putting any effective configuration in the temporary git-dir.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(git_dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|err| GitSubprocessError::External(err.to_string()))?;
        }
        std::fs::write(git_dir.join("config"), self.effective_config()?)
            .map_err(|err| GitSubprocessError::External(err.to_string()))?;
        let mut ctx = self.at_git_dir(git_dir.to_owned());
        ctx.quarantined = true;
        Ok(ctx)
    }

    /// Reject a stale download if the source configuration (including URL
    /// rewrites and fetch refspecs) changed while Git was running.
    pub(crate) fn check_config(&self, staging: &std::path::Path) -> Result<(), GitSubprocessError> {
        let original = std::fs::read(staging.join("config"))
            .map_err(|err| GitSubprocessError::External(err.to_string()))?;
        if self.effective_config()? != original {
            return Err(GitSubprocessError::External(
                "Git configuration changed during fetch. Retry the fetch.".into(),
            ));
        }
        Ok(())
    }

    fn effective_config(&self) -> Result<Vec<u8>, GitSubprocessError> {
        let mut command = self.create_command();
        command.args(["config", "--null", "--list", "--includes"]);
        let bytes = output(command)?;
        fn quoted(output: &mut Vec<u8>, value: &[u8]) {
            output.push(b'"');
            for byte in value {
                match byte {
                    b'\\' => output.extend_from_slice(br"\\"),
                    b'"' => output.extend_from_slice(br#"\""#),
                    b'\n' => output.extend_from_slice(br"\n"),
                    b'\t' => output.extend_from_slice(br"\t"),
                    byte => output.push(*byte),
                }
            }
            output.push(b'"');
        }
        let mut config = Vec::new();
        for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let (key, value) = record.split_once_str(b"\n").unwrap_or((record, b"true"));
            let Some((section, rest)) = key.split_once_str(b".") else {
                continue;
            };
            if section.eq_ignore_ascii_case(b"include")
                || section.eq_ignore_ascii_case(b"includeif")
            {
                continue;
            }
            config.push(b'[');
            config.extend_from_slice(section);
            let key = if let Some((subsection, key)) = rest.rsplit_once_str(b".") {
                config.push(b' ');
                quoted(&mut config, subsection);
                key
            } else {
                rest
            };
            config.extend_from_slice(b"]\n");
            config.extend_from_slice(key);
            config.extend_from_slice(b" = ");
            quoted(&mut config, value);
            config.push(b'\n');
        }
        Ok(config)
    }

    /// Delegate credential configuration, helpers and prompts to the same Git as fetch.
    #[cfg(feature = "git-network")]
    pub(crate) fn credentials(
        &self,
        action: gix::credentials::helper::Action,
    ) -> std::result::Result<Option<gix::credentials::protocol::Outcome>, gix::Error> {
        use std::io::Write as _;

        use gix::error::ErrorExt as _;
        use gix::error::ResultExt as _;

        let failure = || gix::error::message("System Git credential operation failed");
        let mut command = self.create_command();
        command
            .args(["credential", action.as_arg(false)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = self.spawn_cmd(command).or_raise_erased(failure)?;
        let mut input = child.stdin.take().expect("credential stdin is piped");
        let written = action
            .send(&mut input)
            .and_then(|()| input.write_all(b"\n"));
        drop(input);
        if written.is_err() {
            drop(child.kill());
            drop(child.wait());
            return Err(failure().raise_erased().into());
        }
        let result = child.wait_with_output().or_raise_erased(failure)?;
        if !result.status.success() {
            return Err(failure().raise_erased().into());
        }
        let outcome = if action.expects_output() {
            let options = action.context().expect("Get has context").options;
            let context = gix::credentials::protocol::Context::from_bytes(&result.stdout, options)
                .map_err(|_| failure().raise_erased())?;
            Some(gix::credentials::helper::Outcome {
                username: context.username.clone(),
                password: context.password.clone(),
                oauth_refresh_token: context.oauth_refresh_token.clone(),
                quit: context.quit.unwrap_or(false),
                next: context.into(),
            })
        } else {
            None
        };
        gix::credentials::protocol::helper_outcome_to_result(outcome, action)
    }

    /// Spawn the git command
    pub(crate) fn spawn_cmd(&self, mut git_cmd: Command) -> Result<Child, GitSubprocessError> {
        tracing::debug!(cmd = ?git_cmd, "spawning a git subprocess");

        git_cmd.spawn().map_err(|error| {
            if self.options.executable_path.is_absolute() {
                GitSubprocessError::Spawn {
                    path: self.options.executable_path.clone(),
                    error,
                }
            } else {
                GitSubprocessError::SpawnInPath {
                    path: self.options.executable_path.clone(),
                    error,
                }
            }
        })
    }

    /// Perform a git fetch
    ///
    /// [`GitFetchStatus::NoRemoteRef`] is returned if ref doesn't exist. Note
    /// that `git` only returns one failed ref at a time.
    pub(crate) fn spawn_fetch(
        &self,
        remote_name: &RemoteName,
        refspecs: &[RefSpec],
        negative_refspecs: &[NegativeRefSpec],
        callback: &mut dyn GitSubprocessCallback,
        depth: Option<GitFetchDepth>,
    ) -> Result<GitFetchStatus, GitSubprocessError> {
        if refspecs.is_empty() {
            return Ok(GitFetchStatus::Updates(GitRefUpdates::default()));
        }
        let mut command = self.create_command();
        command.stdout(Stdio::piped());
        // attempt to prune stale refs with --prune
        // --no-write-fetch-head ensures our request is invisible to other parties
        if self.quarantined {
            // Keep even small transfers packed for atomic installation.
            command.args([
                "-c",
                "fetch.unpackLimit=1",
                "-c",
                "fetch.writeCommitGraph=false",
            ]);
        }
        command.args(["fetch", "--porcelain", "--prune", "--no-write-fetch-head"]);
        if self.quarantined {
            command.arg("--no-auto-maintenance");
        }
        if callback.needs_progress() {
            request_progress(&mut command);
        }
        match depth {
            Some(GitFetchDepth::Depth(depth)) => {
                command.arg(format!("--depth={depth}"));
            }
            Some(GitFetchDepth::Unshallow) if self.git_dir.join("shallow").is_file() => {
                command.arg("--unshallow");
            }
            Some(GitFetchDepth::UnshallowSince(timestamp)) => {
                command.arg(format!("--shallow-since=@{timestamp}"));
            }
            _ => {}
        }
        // Only the refspecs arguments should be respected
        command.arg("--refmap=");
        // Tags should be fetched explicitly by the refspecs
        command.arg("--no-tags");
        command.arg("--").arg(remote_name.as_str());
        command.args(
            refspecs
                .iter()
                .map(|x| x.to_git_format())
                .chain(negative_refspecs.iter().map(|x| x.to_git_format())),
        );

        let output = run_with_progress(self, command, callback)?;

        parse_git_fetch_output(&output)
    }

    /// Let Git check the initial pack's connectivity while indexing it.
    pub(crate) fn clone_initial_pack(
        &self,
        url: &gix::Url,
        remote: &RemoteName,
        refspecs: &[RefSpec],
        target: &Path,
        callback: &mut dyn GitSubprocessCallback,
    ) -> Result<(), GitSubprocessError> {
        let mut command = self.base_command();
        command.args([
            "clone",
            "--quiet",
            "--bare",
            "--no-local",
            "--no-tags",
            "--template=",
            "--origin",
            remote.as_str(),
        ]);
        for spec in refspecs {
            command.arg("-c").arg(format!(
                "remote.{}.fetch={}",
                remote.as_str(),
                spec.to_git_format()
            ));
        }
        if callback.needs_progress() {
            request_progress(&mut command);
        }
        command
            .arg("--")
            .arg(
                url.to_bstring()
                    .to_os_str()
                    .map_err(|err| GitSubprocessError::External(err.to_string()))?,
            )
            .arg(target);
        command.stdout(Stdio::piped());
        let output = run_with_progress(self, command, callback)?;
        if !output.status.success() {
            if let Some(remote) = parse_no_such_remote(&output.stderr) {
                return Err(GitSubprocessError::NoSuchRepository(remote));
            }
            return Err(external_git_error(&output.stderr));
        }
        Ok(())
    }

    /// Ask for HEAD alone on the common path. A missing HEAD can mean either an
    /// empty repository or a broken default branch, so only then list all refs.
    pub(crate) fn spawn_ls_remote_head(
        &self,
        remote_name: &RemoteName,
    ) -> Result<GitRemoteHead, GitSubprocessError> {
        let list = |patterns: &[&str]| {
            let mut command = self.create_command();
            command.args(["ls-remote", "--symref", "--", remote_name.as_str()]);
            command.args(patterns).stdout(Stdio::piped());
            let output = wait_with_output(self.spawn_cmd(command)?)?;
            if parse_object_format_mismatch(&output.stderr) {
                return Err(GitSubprocessError::ObjectFormatMismatch);
            }
            Ok(parse_git_remote_show_output(output)?.stdout)
        };
        let head = list(&["HEAD"])?;
        if let Some(name) = head.lines().find_map(|line| {
            line.strip_prefix(b"ref: refs/heads/")?
                .strip_suffix(b"\tHEAD")
        }) {
            let name = name.to_str().map_err(|err| {
                GitSubprocessError::External(format!("Non-UTF-8 default branch: {err}"))
            })?;
            return Ok(GitRemoteHead::Branch(name.into()));
        }
        if head.is_empty() && list(&[])?.is_empty() {
            return Ok(GitRemoteHead::Empty);
        }
        Ok(GitRemoteHead::Unresolved)
    }

    /// How we retrieve the remote's default branch:
    ///
    /// `git remote show <remote_name>`
    ///
    /// dumps a lot of information about the remote, with a line such as:
    /// `  HEAD branch: <default_branch>`
    pub(crate) fn spawn_remote_show(
        &self,
        remote_name: &RemoteName,
    ) -> Result<Option<RefNameBuf>, GitSubprocessError> {
        let mut command = self.create_command();
        command.stdout(Stdio::piped());
        command.args(["remote", "show", "--", remote_name.as_str()]);
        let output = wait_with_output(self.spawn_cmd(command)?)?;

        let output = parse_git_remote_show_output(output)?;

        // find the HEAD branch line in the output
        let maybe_branch = parse_git_remote_show_default_branch(&output.stdout)?;
        Ok(maybe_branch.map(Into::into))
    }

    /// Lists exact branch targets at the push destination without fetching objects.
    pub(crate) fn query_push_branches(
        &self,
        remote: &RemoteName,
        names: &[String],
        callback: &mut dyn GitSubprocessCallback,
    ) -> Result<Vec<(RefNameBuf, gix::ObjectId)>, GitSubprocessError> {
        let mut command = self.create_command();
        command.args([
            "remote",
            "get-url",
            "--push",
            "--all",
            "--",
            remote.as_str(),
        ]);
        command.stdout(Stdio::piped());
        let output = wait_with_output(self.spawn_cmd(command)?)?;
        if !output.status.success() {
            return Err(external_git_error(&output.stderr));
        }

        let urls = output.stdout.lines().collect_vec();
        let [url] = urls.as_slice() else {
            return Err(GitSubprocessError::External(
                "Direct branch deletion requires exactly one push URL per remote".to_owned(),
            ));
        };
        let mut command = self.create_command();
        command.args(["ls-remote", "--refs", "--"]);
        command.arg(
            url.to_os_str()
                .map_err(|err| GitSubprocessError::External(err.to_string()))?,
        );
        command.args(names.iter().map(|name| format!("refs/heads/{name}")));
        command.stdout(Stdio::piped());
        let output = run_with_progress(self, command, callback)?;
        if !output.status.success() {
            return Err(external_git_error(&output.stderr));
        }

        let mut branches = Vec::new();
        for line in output.stdout.lines() {
            let line = std::str::from_utf8(line)
                .map_err(|err| GitSubprocessError::External(err.to_string()))?;
            let Some((oid, name)) = line.split_once('\t') else {
                return Err(GitSubprocessError::External(
                    "Invalid ls-remote output".to_owned(),
                ));
            };
            let Some(name) = name.strip_prefix("refs/heads/") else {
                continue;
            };
            if names.iter().any(|requested| requested == name) {
                let oid = gix::ObjectId::from_hex(oid.as_bytes())
                    .map_err(|err| GitSubprocessError::External(err.to_string()))?;
                branches.push((name.into(), oid));
            }
        }

        Ok(branches)
    }

    /// Push references to git
    ///
    /// All pushes are forced, using --force-with-lease to perform a test&set
    /// operation on the remote repository
    ///
    /// Return tuple with
    ///     1. refs that failed to push
    ///     2. refs that succeeded to push
    pub(crate) fn spawn_push(
        &self,
        remote_name: &RemoteName,
        references: &[RefToPush],
        callback: &mut dyn GitSubprocessCallback,
        options: &GitPushOptions,
    ) -> Result<GitPushStats, GitSubprocessError> {
        if references.is_empty() {
            // Don't attempt to push the default targets
            return Ok(GitPushStats::default());
        }
        let mut command = self.create_command();
        command.stdout(Stdio::piped());
        // Exclude all fetch mappings to prevent push from updating tracking
        // refs. An empty `-c remote.<name>.fetch=` entry doesn't disable the
        // configured refspecs.
        //
        // Git checks negative refspecs by reversing positive mappings, even
        // when querying by source. Add a dummy mapping so every source reaches
        // the exclusion check. For refs/heads/main -> refs/remotes/origin/main,
        // it tries to match refs/heads/main against refs/remotes/origin/* and
        // dummy refs/*, and translates "back" to refs/jj/dummy/heads/main,
        // which matches ^refs/*.
        //
        // https://github.com/git/git/blob/v2.42.0/remote.c#L891
        command
            .arg("-c")
            .arg(format!(
                "remote.{}.fetch=refs/jj/dummy/*:refs/*",
                remote_name.as_str()
            ))
            .arg("-c")
            .arg(format!("remote.{}.fetch=^refs/*", remote_name.as_str()));
        // Currently kk does not support commit hooks, so we prevent git from running
        // them
        //
        // https://github.com/jj-vcs/jj/issues/3577 and https://github.com/jj-vcs/jj/issues/405
        // offer more context
        command.args(["push", "--porcelain", "--no-verify"]);
        if callback.needs_progress() {
            request_progress(&mut command);
        }
        command.args(
            options
                .remote_push_options
                .iter()
                .map(|option| format!("--push-option={option}")),
        );
        command.args(
            references
                .iter()
                .map(|reference| format!("--force-with-lease={}", reference.to_git_lease())),
        );
        command.args(["--", remote_name.as_str()]);
        // with --force-with-lease we cannot have the forced refspec,
        // as it ignores the lease
        command.args(
            references
                .iter()
                .map(|r| r.refspec.to_git_format_not_forced()),
        );

        let output = run_with_progress(self, command, callback)?;

        parse_git_push_output(output)
    }
}

/// Generate a GitSubprocessError::ExternalGitError if the stderr output was not
/// recognizable
fn external_git_error(stderr: &[u8]) -> GitSubprocessError {
    GitSubprocessError::External(format!(
        "External git program failed:\n{}",
        stderr.to_str_lossy()
    ))
}

const ERROR_PREFIXES: &[&[u8]] = &[
    // error_builtin() in usage.c
    b"error: ",
    // die_message_builtin() in usage.c
    b"fatal: ",
    // usage_builtin() in usage.c
    b"usage: ",
    // handle_option() in git.c
    b"unknown option: ",
];

/// Parse no such remote errors output from git
///
/// Returns the remote that wasn't found
///
/// To say this, git prints out a lot of things, but the first line is of the
/// form:
/// `fatal: '<remote>' does not appear to be a git repository`
/// or
/// `fatal: '<remote>': Could not resolve host: invalid-remote`
fn parse_no_such_remote(stderr: &[u8]) -> Option<String> {
    let first_line = stderr.lines().next()?;
    let suffix = first_line
        .strip_prefix(b"fatal: '")
        .or_else(|| first_line.strip_prefix(b"fatal: unable to access '"))?;

    suffix
        .strip_suffix(b"' does not appear to be a git repository")
        .or_else(|| suffix.strip_suffix(b"': Could not resolve host: invalid-remote"))
        .map(|remote| remote.to_str_lossy().into_owned())
}

/// Parse error from refspec not present on the remote
///
/// This returns
///     Some(local_ref) that wasn't found by the remote
///     None if this wasn't the error
///
/// On git fetch even though --prune is specified, if a particular
/// refspec is asked for but not present in the remote, git will error out.
///
/// Git only reports one of these errors at a time, so we only look at the first
/// line
///
/// The first line is of the form:
/// `fatal: couldn't find remote ref refs/heads/<ref>`
fn parse_no_remote_ref(stderr: &[u8]) -> Option<String> {
    let first_line = stderr.lines().next()?;
    first_line
        .strip_prefix(b"fatal: couldn't find remote ref ")
        .map(|refname| refname.to_str_lossy().into_owned())
}

fn parse_object_format_mismatch(stderr: &[u8]) -> bool {
    stderr.lines().next().is_some_and(|first_line| {
        first_line.starts_with(b"fatal: mismatched algorithms: ")
            || first_line.starts_with(b"fatal: the server does not support algorithm ")
            || first_line == b"fatal: Server does not support this repository's object format"
            || first_line
                == b"fatal: the receiving end does not support this repository's hash algorithm"
    })
}

/// Parse remote tracking branch not found
///
/// This returns true if the error was detected
///
/// if a branch is asked for but is not present, kk will detect it post-hoc
/// so, we want to ignore these particular errors with git
///
/// The first line is of the form:
/// `error: remote-tracking branch '<branch>' not found`
fn parse_no_remote_tracking_branch(stderr: &[u8]) -> Option<String> {
    let first_line = stderr.lines().next()?;

    let suffix = first_line.strip_prefix(b"error: remote-tracking branch '")?;

    suffix
        .strip_suffix(b"' not found.")
        .or_else(|| suffix.strip_suffix(b"' not found"))
        .map(|branch| branch.to_str_lossy().into_owned())
}

/// Parse unknown options
///
/// Return the unknown option
///
/// If a user is running a very old git version, our commands may fail
/// We want to give a good error in this case
fn parse_unknown_option(stderr: &[u8]) -> Option<String> {
    let first_line = stderr.lines().next()?;
    first_line
        .strip_prefix(b"unknown option: --")
        .or(first_line
            .strip_prefix(b"error: unknown option `")
            .and_then(|s| s.strip_suffix(b"'")))
        .map(|s| s.to_str_lossy().into())
}

/// Status of underlying `git fetch` operation.
#[derive(Clone, Debug)]
pub enum GitFetchStatus {
    /// Successfully fetched refs. There may be refs that couldn't be updated.
    Updates(GitRefUpdates),
    /// Fully-qualified ref that failed to fetch.
    ///
    /// Note that `git fetch` only returns one error at a time.
    NoRemoteRef(String),
}

fn parse_git_fetch_output(output: &Output) -> Result<GitFetchStatus, GitSubprocessError> {
    if output.status.success() {
        let updates = parse_ref_updates(&output.stdout)?;
        return Ok(GitFetchStatus::Updates(updates));
    }

    // There are some git errors we want to parse out
    if let Some(option) = parse_unknown_option(&output.stderr) {
        return Err(GitSubprocessError::UnsupportedGitOption(option));
    }

    if let Some(remote) = parse_no_such_remote(&output.stderr) {
        return Err(GitSubprocessError::NoSuchRepository(remote));
    }

    if parse_object_format_mismatch(&output.stderr) {
        return Err(GitSubprocessError::ObjectFormatMismatch);
    }

    if let Some(refspec) = parse_no_remote_ref(&output.stderr) {
        return Ok(GitFetchStatus::NoRemoteRef(refspec));
    }

    let updates = parse_ref_updates(&output.stdout)?;
    if !updates.rejected.is_empty() || parse_no_remote_tracking_branch(&output.stderr).is_some() {
        Ok(GitFetchStatus::Updates(updates))
    } else {
        Err(external_git_error(&output.stderr))
    }
}

/// Local changes made by `git fetch`.
#[derive(Clone, Debug, Default)]
pub struct GitRefUpdates {
    /// Git ref `(name, (old_oid, new_oid))`s that are successfully updated.
    ///
    /// `old_oid`/`new_oid` may be null or point to non-commit objects such as
    /// tags.
    #[cfg_attr(not(test), expect(dead_code))] // unused as of now
    pub updated: Vec<(GitRefNameBuf, Diff<gix::ObjectId>)>,
    /// Git ref `(name, (old_oid, new_oid)`s that are rejected or failed to
    /// update.
    pub rejected: Vec<(GitRefNameBuf, Diff<gix::ObjectId>)>,
}

/// Parses porcelain output of `git fetch`.
fn parse_ref_updates(stdout: &[u8]) -> Result<GitRefUpdates, GitSubprocessError> {
    let mut updated = vec![];
    let mut rejected = vec![];
    for (i, line) in stdout.lines().enumerate() {
        let parse_err = |message: &str| {
            GitSubprocessError::External(format!(
                "Line {line_no}: {message}: {line}",
                line_no = i + 1,
                line = BStr::new(line)
            ))
        };
        // <flag> <old-object-id> <new-object-id> <local-reference>
        // (<flag> may be space)
        let mut line_bytes = line.iter();
        let flag = *line_bytes.next().ok_or_else(|| parse_err("empty line"))?;
        if line_bytes.next() != Some(&b' ') {
            return Err(parse_err("no flag separator found"));
        }
        let [old_oid, new_oid, name] = line_bytes
            .as_slice()
            .splitn(3, |&b| b == b' ')
            .collect_array()
            .ok_or_else(|| parse_err("unexpected number of columns"))?;
        let name: GitRefNameBuf = str::from_utf8(name)
            .map_err(|_| parse_err("non-UTF-8 ref name"))?
            .into();
        let old_oid = gix::ObjectId::from_hex(old_oid).map_err(|_| parse_err("invalid old oid"))?;
        let new_oid = gix::ObjectId::from_hex(new_oid).map_err(|_| parse_err("invalid new oid"))?;
        let oid_diff = Diff::new(old_oid, new_oid);
        match flag {
            // ' ' for a successfully fetched fast-forward
            // '+' for a successful forced update
            // '-' for a successfully pruned ref
            // 't' for a successful tag update
            // '*' for a successfully fetched new ref
            b' ' | b'+' | b'-' | b't' | b'*' => updated.push((name, oid_diff)),
            // '!' for a ref that was rejected or failed to update
            b'!' => rejected.push((name, oid_diff)),
            // '=' for a ref that was up to date and did not need fetching
            // (included when --verbose)
            b'=' => {}
            _ => return Err(parse_err("unknown flag")),
        }
    }
    Ok(GitRefUpdates { updated, rejected })
}

fn parse_git_remote_show_output(output: Output) -> Result<Output, GitSubprocessError> {
    if output.status.success() {
        return Ok(output);
    }

    // There are some git errors we want to parse out
    if let Some(option) = parse_unknown_option(&output.stderr) {
        return Err(GitSubprocessError::UnsupportedGitOption(option));
    }

    if let Some(remote) = parse_no_such_remote(&output.stderr) {
        return Err(GitSubprocessError::NoSuchRepository(remote));
    }

    Err(external_git_error(&output.stderr))
}

fn parse_git_remote_show_default_branch(
    stdout: &[u8],
) -> Result<Option<String>, GitSubprocessError> {
    stdout
        .lines()
        .map(|x| x.trim())
        .find(|x| x.starts_with_str("HEAD branch:"))
        .inspect(|x| tracing::debug!(line = ?x.to_str_lossy(), "default branch"))
        .and_then(|x| x.split_str(" ").last().map(|y| y.trim()))
        .filter(|branch_name| branch_name != b"(unknown)")
        .map(|branch_name| branch_name.to_str())
        .transpose()
        .map_err(|e| GitSubprocessError::External(format!("git remote output is not utf-8: {e:?}")))
        .map(|b| b.map(|x| x.to_string()))
}

// git-push porcelain has the following format (per line)
// `<flag>\t<from>:<to>\t<summary> (<reason>)`
//
// <flag> is one of:
//     ' ' for a successfully pushed fast-forward;
//      + for a successful forced update
//      - for a successfully deleted ref
//      * for a successfully pushed new ref
//      !  for a ref that was rejected or failed to push; and
//      =  for a ref that was up to date and did not need pushing.
//
// <from>:<to> is the refspec
//
// <summary> is extra info (commit ranges or reason for rejected)
//
// <reason> is a human-readable explanation
fn parse_ref_pushes(stdout: &[u8]) -> Result<GitPushStats, GitSubprocessError> {
    if !stdout.starts_with(b"To ") {
        return Err(GitSubprocessError::External(format!(
            "Git push output unfamiliar:\n{}",
            stdout.to_str_lossy()
        )));
    }

    let mut push_stats = GitPushStats::default();
    for (idx, line) in stdout
        .lines()
        .skip(1)
        .take_while(|line| line != b"Done")
        .enumerate()
    {
        tracing::debug!("response #{idx}: {}", line.to_str_lossy());
        let [flag, reference, summary] = line.split_str("\t").collect_array().ok_or_else(|| {
            GitSubprocessError::External(format!(
                "Line #{idx} of git-push has unknown format: {}",
                line.to_str_lossy()
            ))
        })?;
        let full_refspec = reference
            .to_str()
            .map_err(|e| {
                format!(
                    "Line #{} of git-push has non-utf8 refspec {}: {}",
                    idx,
                    reference.to_str_lossy(),
                    e
                )
            })
            .map_err(GitSubprocessError::External)?;

        let reference: GitRefNameBuf = full_refspec
            .split_once(':')
            .map(|(_refname, reference)| reference.into())
            .ok_or_else(|| {
                GitSubprocessError::External(format!(
                    "Line #{idx} of git-push has full refspec without named ref: {full_refspec}"
                ))
            })?;

        match flag {
            // ' ' for a successfully pushed fast-forward;
            //  + for a successful forced update
            //  - for a successfully deleted ref
            //  * for a successfully pushed new ref
            //  =  for a ref that was up to date and did not need pushing.
            b"+" | b"-" | b"*" | b"=" | b" " => {
                push_stats.pushed.push(reference);
            }
            // ! for a ref that was rejected or failed to push; and
            b"!" => {
                if let Some(reason) = summary.strip_prefix(b"[remote rejected]") {
                    let reason = reason
                        .strip_prefix(b" (")
                        .and_then(|r| r.strip_suffix(b")"))
                        .map(|x| x.to_str_lossy().into_owned());
                    push_stats.remote_rejected.push((reference, reason));
                } else {
                    let reason = summary
                        .split_once_str("]")
                        .and_then(|(_, reason)| reason.strip_prefix(b" ("))
                        .and_then(|r| r.strip_suffix(b")"))
                        .map(|x| x.to_str_lossy().into_owned());
                    push_stats.rejected.push((reference, reason));
                }
            }
            unknown => {
                return Err(GitSubprocessError::External(format!(
                    "Line #{} of git-push starts with an unknown flag '{}': '{}'",
                    idx,
                    unknown.to_str_lossy(),
                    line.to_str_lossy()
                )));
            }
        }
    }

    Ok(push_stats)
}

// on Ok, return a tuple with
//  1. list of failed references from test and set
//  2. list of successful references pushed
fn parse_git_push_output(output: Output) -> Result<GitPushStats, GitSubprocessError> {
    if output.status.success() {
        let ref_pushes = parse_ref_pushes(&output.stdout)?;
        return Ok(ref_pushes);
    }

    if let Some(option) = parse_unknown_option(&output.stderr) {
        return Err(GitSubprocessError::UnsupportedGitOption(option));
    }

    if let Some(remote) = parse_no_such_remote(&output.stderr) {
        return Err(GitSubprocessError::NoSuchRepository(remote));
    }

    if parse_object_format_mismatch(&output.stderr) {
        return Err(GitSubprocessError::ObjectFormatMismatch);
    }

    if output
        .stderr
        .lines()
        .any(|line| line.starts_with(b"error: failed to push some refs to "))
    {
        parse_ref_pushes(&output.stdout)
    } else {
        Err(external_git_error(&output.stderr))
    }
}

/// Handles Git command outputs.
pub trait GitSubprocessCallback {
    /// Whether to request progress information.
    fn needs_progress(&self) -> bool;

    /// Optional observer for individual Git transfer phases and LFS output.
    fn transfer_progress(&self) -> Progress {
        Progress::default()
    }

    /// Progress of local and remote operations.
    fn progress(&mut self, progress: &GitProgress) -> io::Result<()>;

    /// Single-line message that doesn't look like remote sideband or error.
    ///
    /// This may include authentication request from credential helpers.
    fn local_sideband(
        &mut self,
        message: &[u8],
        term: Option<GitSidebandLineTerminator>,
    ) -> io::Result<()>;

    /// Single-line sideband message received from remote.
    fn remote_sideband(
        &mut self,
        message: &[u8],
        term: Option<GitSidebandLineTerminator>,
    ) -> io::Result<()>;
}

/// Newline character that terminates sideband message line.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum GitSidebandLineTerminator {
    /// CR to remain on the same line.
    Cr = b'\r',
    /// LF to move to the next line.
    Lf = b'\n',
}

impl GitSidebandLineTerminator {
    /// Returns byte representation.
    pub fn as_byte(self) -> u8 {
        self as u8
    }
}

fn wait_with_output(child: Child) -> Result<Output, GitSubprocessError> {
    child.wait_with_output().map_err(GitSubprocessError::Wait)
}

/// Git splits a meter across lines when it inherits a narrow terminal's
/// COLUMNS. Only kk should wrap or truncate the parsed progress information.
pub(crate) fn request_progress(command: &mut Command) {
    command.arg("--progress").env("COLUMNS", "256");
}

/// Like `wait_with_output()`, but also emits sideband data through callback.
///
/// Git remotes can send custom messages on fetch and push, which the `git`
/// command prepends with `remote: `.
///
/// For instance, these messages can provide URLs to create Pull Requests
/// e.g.:
/// ```ignore
/// $ kk push -c @
/// [...]
/// remote:
/// remote: Create a pull request for 'branch' on GitHub by visiting:
/// remote:      https://github.com/user/repo/pull/new/branch
/// remote:
/// ```
///
/// The returned `stderr` content does not include sideband messages.
fn run_with_progress(
    context: &GitSubprocessContext,
    command: Command,
    callback: &mut dyn GitSubprocessCallback,
) -> Result<Output, GitSubprocessError> {
    let meter = Meter::before_spawn(callback.transfer_progress());
    wait_with_streams(context.spawn_cmd(command)?, callback, meter, None)
}

/// LFS meters are written to stdout, unlike Git's porcelain and stderr.
pub(crate) fn wait_with_lfs_progress(
    child: Child,
    callback: &mut dyn GitSubprocessCallback,
    target: &str,
    meter: Meter,
) -> Result<Output, GitSubprocessError> {
    wait_with_streams(
        child,
        callback,
        Meter::new(Progress::default()),
        Some((target, meter)),
    )
}

fn wait_with_streams(
    mut child: Child,
    callback: &mut dyn GitSubprocessCallback,
    stderr_meter: Meter,
    lfs: Option<(&str, Meter)>,
) -> Result<Output, GitSubprocessError> {
    let streams = thread::scope(|s| -> io::Result<_> {
        drop(child.stdin.take());
        let mut child_stdout = child.stdout.take().expect("stdout should be piped");
        let mut child_stderr = child.stderr.take().expect("stderr should be piped");
        let (lfs_target, lfs_progress) = lfs.unzip();
        let thread = s.spawn(move || -> io::Result<_> {
            if let Some(progress) = lfs_progress {
                return read_transfer_output(child_stdout, progress);
            }
            let mut buf = Vec::new();
            child_stdout.read_to_end(&mut buf)?;
            Ok(buf)
        });
        let stderr =
            read_to_end_with_progress(&mut child_stderr, callback, lfs_target, stderr_meter)?;
        let stdout = thread.join().expect("reader thread wouldn't panic")?;
        Ok((stdout, stderr))
    })
    .map_err(GitSubprocessError::Wait);
    let status = child.wait().map_err(GitSubprocessError::Wait)?;
    let (stdout, stderr) = streams?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Progress of underlying `git` command operation.
#[derive(Clone, Debug, Default)]
pub struct GitProgress {
    /// `(frac, total)` of "Resolving deltas".
    pub deltas: (u64, u64),
    /// `(frac, total)` of "Receiving objects".
    pub objects: (u64, u64),
    /// `(frac, total)` of remote "Counting objects".
    pub counted_objects: (u64, u64),
    /// `(frac, total)` of remote "Compressing objects".
    pub compressed_objects: (u64, u64),
}

// TODO: maybe let callers print each field separately and remove overall()?
impl GitProgress {
    /// Overall progress normalized to 0 to 1 range.
    pub fn overall(&self) -> f32 {
        if self.total() != 0 {
            self.fraction() as f32 / self.total() as f32
        } else {
            0.0
        }
    }

    fn fraction(&self) -> u64 {
        self.objects.0 + self.deltas.0 + self.counted_objects.0 + self.compressed_objects.0
    }

    fn total(&self) -> u64 {
        self.objects.1 + self.deltas.1 + self.counted_objects.1 + self.compressed_objects.1
    }
}

/// Current rate and byte count are already calculated by the transport.
/// Keep them as displayed (the protocol uses human-readable units).
pub(crate) struct Meter {
    observer: Progress,
    prompt: Option<TerminalSuspension>,
    current: Option<(&'static str, Option<u64>)>,
    task: Task,
}

impl Meter {
    fn new(observer: Progress) -> Self {
        Self {
            observer,
            prompt: None,
            current: None,
            task: Task::default(),
        }
    }

    /// Credential helpers can open the controlling terminal even with both
    /// streams piped. Let them own it until transfer activity starts.
    pub(crate) fn before_spawn(observer: Progress) -> Self {
        Self {
            prompt: Some(observer.suspend_terminal()),
            ..Self::new(observer)
        }
    }

    fn consume(&mut self, line: &[u8]) -> bool {
        let line = line.strip_prefix(b"remote: ").unwrap_or(line).trim();
        // Side effects of requesting Git progress on a pipe. Suppress only
        // the transport's statistics, preserving messages from remote hooks.
        static STATISTICS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^(?:Delta compression using up to [0-9]+ threads?|",
                r"Total [0-9]+ \(delta [0-9]+\), reused [0-9]+ \(delta [0-9]+\)",
                r"(?:, pack-reused [0-9]+(?: \(from [0-9]+\))?)?)$",
            ))
            .unwrap()
        });
        if STATISTICS.is_match(line) {
            return true;
        }
        let Some((prefix, body)) = line.split_once_str(":") else {
            return false;
        };
        let name = match prefix {
            b"Downloading LFS objects" => "Downloading LFS objects",
            b"Uploading LFS objects" => "Uploading LFS objects",
            b"Receiving objects" => "Receiving objects",
            b"Writing objects" => "Writing objects",
            b"Unpacking objects" => "Unpacking objects",
            b"Enumerating objects" => "Enumerating objects",
            b"Counting objects" => "Counting objects",
            b"Compressing objects" => "Compressing objects",
            b"Resolving deltas" => "Resolving deltas",
            _ => return false,
        };
        let (done, total) = if let Some((done, total)) = read_progress_line(body) {
            (done, Some(total))
        } else if matches!(prefix, b"Enumerating objects" | b"Counting objects") {
            // Git counts up without a denominator while enumerating.
            let body = body.trim();
            let count = body.strip_suffix(b", done.").unwrap_or(body);
            let Some(done) = count.to_str().ok().and_then(|s| s.parse::<u64>().ok()) else {
                return false;
            };
            (done, None)
        } else {
            return false;
        };
        self.prompt = None;
        if self.current != Some((name, total)) {
            self.current = Some((name, total));
            self.task = self.observer.start(name, "objects", total);
        }
        if let Some((_, tail)) = body.split_once_str(")") {
            let detail = tail.trim().strip_prefix(b", ").unwrap_or_default();
            let detail = detail.strip_suffix(b", done.").unwrap_or(detail);
            if detail != b"done." {
                self.task.detail(&String::from_utf8_lossy(detail));
            }
        }
        self.task.set(done);
        // A pre-receive hook can keep the pipe open long after Git finishes
        // writing the pack. Return to the enclosing operation immediately.
        if body.ends_with(b", done.") || body.contains_str(b", completed with ") {
            self.task = Task::default();
            self.current = None;
        }
        true
    }
}

/// Read a meter stream while the process is running. Only retain diagnostics.
fn read_transfer_output(src: impl Read, mut meter: Meter) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(src);
    let mut data = Vec::new();
    let mut skip_lf = false;
    loop {
        let start = data.len();
        read_until_cr_or_lf(&mut reader, &mut data)?;
        if data.len() == start {
            return Ok(data);
        }
        let line = &data[start..];
        if (skip_lf && line == b"\n") || meter.consume(line) {
            skip_lf = line.ends_with(b"\r");
            data.truncate(start);
        } else {
            skip_lf = false;
        }
    }
}

/// Finite snapshot fetches have no porcelain output, but need to preserve
/// stderr diagnostics on failure, including messages without a Git prefix.
pub(crate) fn fetch_with_progress(
    mut command: Command,
    progress: &Progress,
) -> Result<(), GitSubprocessError> {
    let meter = Meter::before_spawn(progress.clone());
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| GitSubprocessError::External(err.to_string()))?;
    let result = read_transfer_output(child.stderr.take().unwrap(), meter);
    let status = child.wait().map_err(GitSubprocessError::Wait)?;
    let diagnostics = result.map_err(GitSubprocessError::Wait)?;
    if !status.success() {
        return Err(GitSubprocessError::External(
            diagnostics.to_str_lossy().into_owned(),
        ));
    }
    Ok(())
}

fn read_to_end_with_progress<R: Read>(
    src: R,
    callback: &mut dyn GitSubprocessCallback,
    lfs_target: Option<&str>,
    mut meter: Meter,
) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::new(src);
    let mut data = Vec::new();
    let mut progress = GitProgress::default();
    let mut skip_lf = false;

    loop {
        // progress sent through sideband channel may be terminated by \r
        let start = data.len();
        read_until_cr_or_lf(&mut reader, &mut data)?;
        let line = &data[start..];
        if line.is_empty() {
            break;
        }

        // Do not block on a lookahead after CR: the process may be waiting
        // for user input. Consume a following LF only for a discarded record.
        if skip_lf && line == b"\n" {
            skip_lf = false;
            data.truncate(start);
            continue;
        }
        skip_lf = line.ends_with(b"\r");
        // kk has already announced this operation. Forwarding the piped
        // announcement can overwrite a prompt written directly to the tty.
        // A failed lookup may start with the same words, so match it exactly.
        if let Some(target) = lfs_target
            && line.trim_end().strip_prefix(b"Fetching reference ") == Some(target.as_bytes())
        {
            data.truncate(start);
            continue;
        }
        // capture error messages which will be interpreted by caller
        if ERROR_PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
            // A concurrent pack transfer can keep writing meters after an
            // error. Retain the exact diagnostic continuation, including CRLF.
            data.extend(read_transfer_output(reader, meter)?);
            break;
        }

        // io::Error coming from callback shouldn't be propagated as an error of
        // "read" operation. The error is suppressed for now.
        // Keep legacy progress callbacks, but discard unsolicited meters
        // from wrappers even when the user did not request progress.
        if (meter.observer.is_enabled() || !callback.needs_progress()) && meter.consume(line) {
            data.truncate(start);
        } else if update_progress(line, &mut progress.objects, b"Receiving objects:")
            || update_progress(line, &mut progress.deltas, b"Resolving deltas:")
            || update_progress(
                line,
                &mut progress.counted_objects,
                b"remote: Counting objects:",
            )
            || update_progress(
                line,
                &mut progress.compressed_objects,
                b"remote: Compressing objects:",
            )
        {
            callback.progress(&progress).ok();
            data.truncate(start);
        } else if let Some(message) = line.strip_prefix(b"remote: ") {
            let (body, term) = trim_sideband_line(message);
            skip_lf = false;
            callback.remote_sideband(body, term).ok();
            data.truncate(start);
        } else {
            let (body, term) = trim_sideband_line(line);
            skip_lf = false;
            callback.local_sideband(body, term).ok();
            data.truncate(start);
        }
    }
    Ok(data)
}

fn update_progress(line: &[u8], progress: &mut (u64, u64), prefix: &[u8]) -> bool {
    let Some(counts) = line.strip_prefix(prefix).and_then(read_progress_line) else {
        return false;
    };
    *progress = counts;
    true
}

fn read_until_cr_or_lf<R: io::BufRead + ?Sized>(
    reader: &mut R,
    dest_buf: &mut Vec<u8>,
) -> io::Result<()> {
    loop {
        let data = match reader.fill_buf() {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let (n, found) = match data.iter().position(|&b| matches!(b, b'\r' | b'\n')) {
            Some(i) => (i + 1, true),
            None => (data.len(), false),
        };

        dest_buf.extend_from_slice(&data[..n]);
        reader.consume(n);

        if found || n == 0 {
            return Ok(());
        }
    }
}

/// Match just the body of a Git or Git LFS meter. Parenthesized numbers
/// also occur in hook diagnostics, so validate the entire line.
fn read_progress_line(line: &[u8]) -> Option<(u64, u64)> {
    static METER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:(?:[0-9]{1,2}|100)% +)?\(([0-9]+)/([0-9]+)\)",
            r"(?:, [0-9.]+ (?:bytes?|[kKMGTPE]?i?B)",
            r"(?: +\| +[0-9.]+ (?:bytes?|[kKMGTPE]?i?B)/s)?)?",
            r"(?:, done\.|, completed with [0-9]+ local objects?\.)?$",
        ))
        .unwrap()
    });
    let captures = METER.captures(line.trim())?;
    let frac = captures[1].to_str().ok()?.parse().ok()?;
    let total = captures[2].to_str().ok()?.parse().ok()?;
    (frac <= total).then_some((frac, total))
}

/// Removes trailing spaces from sideband line, which may be padded by the `git`
/// CLI in order to clear the previous progress line.
fn trim_sideband_line(line: &[u8]) -> (&[u8], Option<GitSidebandLineTerminator>) {
    let (body, term) = match line {
        [body @ .., b'\r'] => (body, Some(GitSidebandLineTerminator::Cr)),
        [body @ .., b'\n'] => (body, Some(GitSidebandLineTerminator::Lf)),
        _ => (line, None),
    };
    let n = body.iter().rev().take_while(|&&b| b == b' ').count();
    (&body[..body.len() - n], term)
}

#[cfg(test)]
mod test {
    use std::assert_matches;
    use std::process::ExitStatus;

    use bstr::BString;
    use indoc::formatdoc;
    use indoc::indoc;

    use super::*;

    const SAMPLE_NO_SUCH_REPOSITORY_ERROR: &[u8] =
        br###"fatal: unable to access 'origin': Could not resolve host: invalid-remote
fatal: Could not read from remote repository.

Please make sure you have the correct access rights
and the repository exists. "###;
    const SAMPLE_NO_SUCH_REMOTE_ERROR: &[u8] =
        br###"fatal: 'origin' does not appear to be a git repository
fatal: Could not read from remote repository.

Please make sure you have the correct access rights
and the repository exists. "###;
    const SAMPLE_NO_REMOTE_REF_ERROR: &[u8] = b"fatal: couldn't find remote ref refs/heads/noexist";
    const SAMPLE_NO_REMOTE_TRACKING_BRANCH_ERROR: &[u8] =
        b"error: remote-tracking branch 'bookmark' not found";
    const SAMPLE_OBJECT_FORMAT_MISMATCH_ERROR: &[u8] =
        b"fatal: mismatched algorithms: client sha1; server sha256";
    const SAMPLE_OBJECT_FORMAT_UNADVERTISED_ERROR: &[u8] =
        b"fatal: the server does not support algorithm 'sha256'";
    const SAMPLE_OBJECT_FORMAT_MISMATCH_V0_ERROR: &[u8] =
        br###"fatal: Server does not support this repository's object format
fatal: the remote end hung up unexpectedly
"###;
    const SAMPLE_PUSH_OBJECT_FORMAT_MISMATCH_ERROR: &[u8] =
        br###"fatal: the receiving end does not support this repository's hash algorithm
fatal: the remote end hung up unexpectedly
"###;
    const SAMPLE_PUSH_REFS_PORCELAIN_OUTPUT: &[u8] = b"To origin
*\tdeadbeef:refs/heads/bookmark1\t[new branch]
+\tdeadbeef:refs/heads/bookmark2\tabcd..dead
-\tdeadbeef:refs/heads/bookmark3\t[deleted branch]
 \tdeadbeef:refs/heads/bookmark4\tabcd..dead
=\tdeadbeef:refs/heads/bookmark5\tabcd..abcd
!\tdeadbeef:refs/heads/bookmark6\t[rejected] (failure lease)
!\tdeadbeef:refs/heads/bookmark7\t[rejected]
!\tdeadbeef:refs/heads/bookmark8\t[remote rejected] (hook failure)
!\tdeadbeef:refs/heads/bookmark9\t[remote rejected]
Done";
    const SAMPLE_OK_STDERR: &[u8] = b"";

    #[derive(Debug, Default)]
    struct GitSubprocessCapture {
        no_progress: bool,
        progress: Vec<GitProgress>,
        local_sideband: Vec<BString>,
        remote_sideband: Vec<BString>,
    }

    impl GitSubprocessCallback for GitSubprocessCapture {
        fn needs_progress(&self) -> bool {
            !self.no_progress
        }

        fn progress(&mut self, progress: &GitProgress) -> io::Result<()> {
            self.progress.push(progress.clone());
            Ok(())
        }

        fn local_sideband(
            &mut self,
            message: &[u8],
            term: Option<GitSidebandLineTerminator>,
        ) -> io::Result<()> {
            self.local_sideband.push(message.into());
            if let Some(term) = term {
                self.local_sideband.push([term.as_byte()].into());
            }
            Ok(())
        }

        fn remote_sideband(
            &mut self,
            message: &[u8],
            term: Option<GitSidebandLineTerminator>,
        ) -> io::Result<()> {
            self.remote_sideband.push(message.into());
            if let Some(term) = term {
                self.remote_sideband.push([term.as_byte()].into());
            }
            Ok(())
        }
    }

    fn exit_status_from_code(code: u8) -> ExitStatus {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt as _; // i32
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt as _; // u32
        ExitStatus::from_raw(code.into())
    }

    #[test]
    fn test_parse_no_such_remote() {
        assert_eq!(
            parse_no_such_remote(SAMPLE_NO_SUCH_REPOSITORY_ERROR),
            Some("origin".to_string())
        );
        assert_eq!(
            parse_no_such_remote(SAMPLE_NO_SUCH_REMOTE_ERROR),
            Some("origin".to_string())
        );
        assert_eq!(parse_no_such_remote(SAMPLE_NO_REMOTE_REF_ERROR), None);
        assert_eq!(
            parse_no_such_remote(SAMPLE_NO_REMOTE_TRACKING_BRANCH_ERROR),
            None
        );
        assert_eq!(
            parse_no_such_remote(SAMPLE_PUSH_REFS_PORCELAIN_OUTPUT),
            None
        );
        assert_eq!(parse_no_such_remote(SAMPLE_OK_STDERR), None);
    }

    #[test]
    fn test_parse_no_remote_ref() {
        assert_eq!(parse_no_remote_ref(SAMPLE_NO_SUCH_REPOSITORY_ERROR), None);
        assert_eq!(parse_no_remote_ref(SAMPLE_NO_SUCH_REMOTE_ERROR), None);
        assert_eq!(
            parse_no_remote_ref(SAMPLE_NO_REMOTE_REF_ERROR),
            Some("refs/heads/noexist".to_string())
        );
        assert_eq!(
            parse_no_remote_ref(SAMPLE_NO_REMOTE_TRACKING_BRANCH_ERROR),
            None
        );
        assert_eq!(parse_no_remote_ref(SAMPLE_PUSH_REFS_PORCELAIN_OUTPUT), None);
        assert_eq!(parse_no_remote_ref(SAMPLE_OK_STDERR), None);
    }

    #[test]
    fn test_parse_object_format_mismatch() {
        assert!(parse_object_format_mismatch(
            SAMPLE_OBJECT_FORMAT_MISMATCH_ERROR
        ));
        assert!(parse_object_format_mismatch(
            SAMPLE_OBJECT_FORMAT_UNADVERTISED_ERROR
        ));
        assert!(parse_object_format_mismatch(
            SAMPLE_OBJECT_FORMAT_MISMATCH_V0_ERROR
        ));
        assert!(parse_object_format_mismatch(
            SAMPLE_PUSH_OBJECT_FORMAT_MISMATCH_ERROR
        ));
        assert!(!parse_object_format_mismatch(
            SAMPLE_NO_SUCH_REPOSITORY_ERROR
        ));
        assert!(!parse_object_format_mismatch(SAMPLE_NO_REMOTE_REF_ERROR));
        assert!(!parse_object_format_mismatch(
            SAMPLE_PUSH_REFS_PORCELAIN_OUTPUT
        ));
        assert!(!parse_object_format_mismatch(SAMPLE_OK_STDERR));
    }

    #[test]
    fn test_parse_no_remote_tracking_branch() {
        assert_eq!(
            parse_no_remote_tracking_branch(SAMPLE_NO_SUCH_REPOSITORY_ERROR),
            None
        );
        assert_eq!(
            parse_no_remote_tracking_branch(SAMPLE_NO_SUCH_REMOTE_ERROR),
            None
        );
        assert_eq!(
            parse_no_remote_tracking_branch(SAMPLE_NO_REMOTE_REF_ERROR),
            None
        );
        assert_eq!(
            parse_no_remote_tracking_branch(SAMPLE_NO_REMOTE_TRACKING_BRANCH_ERROR),
            Some("bookmark".to_string())
        );
        assert_eq!(
            parse_no_remote_tracking_branch(SAMPLE_PUSH_REFS_PORCELAIN_OUTPUT),
            None
        );
        assert_eq!(parse_no_remote_tracking_branch(SAMPLE_OK_STDERR), None);
    }

    #[test]
    fn test_parse_git_fetch_output_rejected() {
        // `git fetch` exists with 1 if there are rejected updates.
        let output = Output {
            status: exit_status_from_code(1),
            stdout: b"! d4d535f1d5795c6027f2872b24b7268ece294209 baad96fead6cdc20d47c55a4069c82952f9ac62c refs/remotes/origin/b\n".to_vec(),
            stderr: b"".to_vec(),
        };
        assert_matches!(
            parse_git_fetch_output(&output),
            Ok(GitFetchStatus::Updates(updates))
                if updates.updated.is_empty() && updates.rejected.len() == 1
        );
    }

    #[test]
    fn test_parse_git_push_output_object_format_mismatch() {
        let output = Output {
            status: exit_status_from_code(128),
            stdout: b"".to_vec(),
            stderr: SAMPLE_PUSH_OBJECT_FORMAT_MISMATCH_ERROR.to_vec(),
        };
        assert_matches!(
            parse_git_push_output(output),
            Err(GitSubprocessError::ObjectFormatMismatch)
        );
    }

    #[test]
    fn test_parse_git_fetch_output_object_format_mismatch() {
        let output = Output {
            status: exit_status_from_code(128),
            stdout: b"".to_vec(),
            stderr: SAMPLE_OBJECT_FORMAT_MISMATCH_ERROR.to_vec(),
        };
        assert_matches!(
            parse_git_fetch_output(&output),
            Err(GitSubprocessError::ObjectFormatMismatch)
        );
    }

    #[test]
    fn test_parse_ref_updates_sample() {
        let sample = indoc! {b"
            * 0000000000000000000000000000000000000000 e80d998ab04be7caeac3a732d74b1708aa3d8b26 refs/remotes/origin/a1
              ebeb70d8c5f972275f0a22f7af6bc9ddb175ebd9 9175cb3250fd266fe46dcc13664b255a19234286 refs/remotes/origin/a2
            + c8303692b8e2f0326cd33873a157b4fa69d54774 798c5e2435e1442946db90a50d47ab90f40c60b7 refs/remotes/origin/a3
            - b2ea51c027e11c0f2871cce2a52e648e194df771 0000000000000000000000000000000000000000 refs/remotes/origin/a4
            ! d4d535f1d5795c6027f2872b24b7268ece294209 baad96fead6cdc20d47c55a4069c82952f9ac62c refs/remotes/origin/b
            = f8e7139764d76132234c13210b6f0abe6b1d9bf6 f8e7139764d76132234c13210b6f0abe6b1d9bf6 refs/remotes/upstream/c
            * 0000000000000000000000000000000000000000 fd5b6a095a77575c94fad4164ab580331316c374 refs/tags/v1.0
            t 0000000000000000000000000000000000000000 3262fedde0224462bb6ac3015dabc427a4f98316 refs/tags/v2.0
        "};
        insta::assert_debug_snapshot!(parse_ref_updates(sample).unwrap(), @r#"
        GitRefUpdates {
            updated: [
                (
                    GitRefNameBuf(
                        "refs/remotes/origin/a1",
                    ),
                    Diff {
                        before: Sha1(0000000000000000000000000000000000000000),
                        after: Sha1(e80d998ab04be7caeac3a732d74b1708aa3d8b26),
                    },
                ),
                (
                    GitRefNameBuf(
                        "refs/remotes/origin/a2",
                    ),
                    Diff {
                        before: Sha1(ebeb70d8c5f972275f0a22f7af6bc9ddb175ebd9),
                        after: Sha1(9175cb3250fd266fe46dcc13664b255a19234286),
                    },
                ),
                (
                    GitRefNameBuf(
                        "refs/remotes/origin/a3",
                    ),
                    Diff {
                        before: Sha1(c8303692b8e2f0326cd33873a157b4fa69d54774),
                        after: Sha1(798c5e2435e1442946db90a50d47ab90f40c60b7),
                    },
                ),
                (
                    GitRefNameBuf(
                        "refs/remotes/origin/a4",
                    ),
                    Diff {
                        before: Sha1(b2ea51c027e11c0f2871cce2a52e648e194df771),
                        after: Sha1(0000000000000000000000000000000000000000),
                    },
                ),
                (
                    GitRefNameBuf(
                        "refs/tags/v1.0",
                    ),
                    Diff {
                        before: Sha1(0000000000000000000000000000000000000000),
                        after: Sha1(fd5b6a095a77575c94fad4164ab580331316c374),
                    },
                ),
                (
                    GitRefNameBuf(
                        "refs/tags/v2.0",
                    ),
                    Diff {
                        before: Sha1(0000000000000000000000000000000000000000),
                        after: Sha1(3262fedde0224462bb6ac3015dabc427a4f98316),
                    },
                ),
            ],
            rejected: [
                (
                    GitRefNameBuf(
                        "refs/remotes/origin/b",
                    ),
                    Diff {
                        before: Sha1(d4d535f1d5795c6027f2872b24b7268ece294209),
                        after: Sha1(baad96fead6cdc20d47c55a4069c82952f9ac62c),
                    },
                ),
            ],
        }
        "#);
    }

    #[test]
    fn test_parse_ref_updates_malformed() {
        assert!(parse_ref_updates(b"").is_ok());
        assert!(parse_ref_updates(b"\n").is_err());
        assert!(parse_ref_updates(b"*\n").is_err());
        let oid = "0000000000000000000000000000000000000000";
        assert!(parse_ref_updates(format!("**{oid} {oid} name\n").as_bytes()).is_err());
    }

    #[test]
    fn test_parse_ref_pushes() {
        assert!(parse_ref_pushes(SAMPLE_NO_SUCH_REPOSITORY_ERROR).is_err());
        assert!(parse_ref_pushes(SAMPLE_NO_SUCH_REMOTE_ERROR).is_err());
        assert!(parse_ref_pushes(SAMPLE_NO_REMOTE_REF_ERROR).is_err());
        assert!(parse_ref_pushes(SAMPLE_NO_REMOTE_TRACKING_BRANCH_ERROR).is_err());
        let GitPushStats {
            pushed,
            rejected,
            remote_rejected,
        } = parse_ref_pushes(SAMPLE_PUSH_REFS_PORCELAIN_OUTPUT).unwrap();
        assert_eq!(
            pushed,
            [
                "refs/heads/bookmark1",
                "refs/heads/bookmark2",
                "refs/heads/bookmark3",
                "refs/heads/bookmark4",
                "refs/heads/bookmark5",
            ]
            .map(GitRefNameBuf::from)
        );
        assert_eq!(
            rejected,
            vec![
                (
                    "refs/heads/bookmark6".into(),
                    Some("failure lease".to_string())
                ),
                ("refs/heads/bookmark7".into(), None),
            ]
        );
        assert_eq!(
            remote_rejected,
            vec![
                (
                    "refs/heads/bookmark8".into(),
                    Some("hook failure".to_string())
                ),
                ("refs/heads/bookmark9".into(), None)
            ]
        );
        assert!(parse_ref_pushes(SAMPLE_OK_STDERR).is_err());
    }

    #[test]
    fn progress_does_not_consume_hook_diagnostics() {
        let sample = b"remote: Writing objects: rejected by policy (1/2)\n\
            remote: Counting objects: check failed (1/3)\n\
            remote: Total time (delta 10), reused cache unavailable\n\
            Resolving deltas: 100% (4/4), completed with errors.\n\
            Unpacking objects: rejected (1/2)\n\
            Delta compression using up to the configured limit failed\n";
        let observer = Progress::new(|_| panic!("unexpected progress event"));
        let result = read_transfer_output(&sample[..], Meter::new(observer)).unwrap();
        assert_eq!(result, sample);
        let mut capture = GitSubprocessCapture::default();
        read_to_end_with_progress(
            &sample[..],
            &mut capture,
            None,
            Meter::new(Progress::default()),
        )
        .unwrap();
        assert_eq!(
            capture.remote_sideband[0],
            "Writing objects: rejected by policy (1/2)"
        );
        assert_eq!(
            capture.remote_sideband[2],
            "Counting objects: check failed (1/3)"
        );
    }

    #[test]
    fn progress_completion_returns_to_enclosing_phase_before_eof() {
        use jj_core::progress::Event;
        let finished = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = finished.clone();
        let mut meter = Meter::new(Progress::new(move |event| {
            if let Event::Finish(phase) = event {
                seen.lock().unwrap().push(phase.position());
            }
        }));
        for batch in 1..=2 {
            assert!(meter.consume(b"Writing objects: 100% (4/4)\r"));
            assert_eq!(finished.lock().unwrap().len(), batch - 1);
            assert!(meter.consume(b"Writing objects: 100% (4/4), 2 KiB | 1 KiB/s, done.\n"));
            assert_eq!(finished.lock().unwrap().len(), batch);
        }
        assert_eq!(*finished.lock().unwrap(), [4, 4]);
    }

    #[test]
    fn progress_after_error_finishes_the_active_transfer_before_eof() {
        use std::io::Write as _;

        use jj_core::progress::Event;
        let (done, finished) = std::sync::mpsc::channel();
        let meter = Meter::new(Progress::new(move |event| {
            if let Event::Finish(phase) = event {
                done.send(phase.position()).unwrap();
            }
        }));
        let (reader, mut writer) = io::pipe().unwrap();
        thread::scope(|scope| {
            let reading = scope.spawn(move || {
                read_to_end_with_progress(reader, &mut GitSubprocessCapture::default(), None, meter)
            });
            writer
                .write_all(
                    b"Writing objects: 50% (2/4)\rerror: rejected\n\
                      Writing objects: 100% (4/4), done.\n",
                )
                .unwrap();
            let count = finished.recv_timeout(std::time::Duration::from_secs(5));
            drop(writer);
            assert_eq!(reading.join().unwrap().unwrap(), b"error: rejected\n");
            assert_eq!(count.unwrap(), 4);
        });
    }

    #[test]
    fn progress_after_error_does_not_pollute_diagnostics() {
        let sample = b"error: transfer failed\r\nReceiving objects: 50% (2/4)\r\ndetails\nlast";
        let expected = b"error: transfer failed\r\ndetails\nlast";
        let meter = || Meter::new(Progress::default());
        assert_eq!(
            read_transfer_output(&sample[..], meter()).unwrap(),
            expected
        );
        let mut capture = GitSubprocessCapture {
            no_progress: true,
            ..Default::default()
        };
        let diagnostics =
            read_to_end_with_progress(&sample[..], &mut capture, None, meter()).unwrap();
        assert_eq!(diagnostics, expected);
        assert!(capture.local_sideband.is_empty());
    }

    #[test]
    fn no_progress_hides_unsolicited_meters_only() {
        let sample = b"remote: Enumerating objects: 42, done.\r\n\
            Writing objects: 50% (1/2)\r\
            remote: Counting objects: policy check failed (1/3)\n";
        let mut callback = GitSubprocessCapture {
            no_progress: true,
            ..Default::default()
        };
        read_to_end_with_progress(
            &sample[..],
            &mut callback,
            None,
            Meter::new(Progress::default()),
        )
        .unwrap();
        assert!(callback.local_sideband.is_empty());
        assert!(callback.progress.is_empty());
        assert_eq!(
            callback.remote_sideband,
            ["Counting objects: policy check failed (1/3)", "\n"]
        );
    }

    #[test]
    fn progress_stream_keeps_diagnostics_and_handles_both_transports() {
        use jj_core::progress::Event;
        let phases = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = phases.clone();
        let progress = Progress::new(move |event| {
            if let Event::Finish(phase) = event {
                seen.lock().unwrap().push((
                    phase.name.to_string(),
                    phase.position(),
                    phase.total,
                    phase.detail(),
                ));
            }
        });
        let sample = b"Delta compression using up to 4 threads\n\
            remote: Total 12 (delta 3), reused 9 (delta 2), pack-reused 0 (from 0)\n\
            remote: Enumerating objects: 10\rremote: Enumerating objects: 24, done.\n\
            remote: Counting objects:  50% (1/2)\r\
            remote: Counting objects: 100% (2/2), done.\n\
            Unpacking objects: 100% (7/7), done.\r\n\
            Resolving deltas: 100% (4/4), completed with 2 local objects.\n\
            Uploading LFS objects:  20% (1/5), 64 KB | 8 KB/s\r\
            Downloading LFS objects: malformed\n\
            failed transfer without newline";
        let diagnostics = read_transfer_output(&sample[..], Meter::new(progress)).unwrap();
        assert_eq!(
            diagnostics,
            b"Downloading LFS objects: malformed\nfailed transfer without newline"
        );
        assert_eq!(
            *phases.lock().unwrap(),
            [
                ("Enumerating objects".to_owned(), 24, None, String::new()),
                ("Counting objects".to_owned(), 2, Some(2), String::new()),
                ("Unpacking objects".to_owned(), 7, Some(7), String::new()),
                (
                    "Resolving deltas".to_owned(),
                    4,
                    Some(4),
                    "completed with 2 local objects.".to_owned()
                ),
                (
                    "Uploading LFS objects".to_owned(),
                    1,
                    Some(5),
                    "64 KB | 8 KB/s".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn test_read_to_end_with_progress() {
        let read = |sample: &[u8]| {
            let mut callback = GitSubprocessCapture::default();
            let output = read_to_end_with_progress(
                &mut &sample[..],
                &mut callback,
                None,
                Meter::new(Progress::default()),
            )
            .unwrap();
            (output, callback)
        };
        const DUMB_SUFFIX: &str = "        ";
        let sample = formatdoc! {"
            remote: line1{DUMB_SUFFIX}
            blah blah
            remote: line2.0{DUMB_SUFFIX}\rremote: line2.1{DUMB_SUFFIX}
            remote: line3{DUMB_SUFFIX}
            Resolving deltas: (12/24)
            fatal: some error message
            continues
        "};

        let (output, callback) = read(sample.as_bytes());
        assert_eq!(callback.local_sideband, ["blah blah", "\n"]);
        assert_eq!(
            callback.remote_sideband,
            [
                "line1", "\n", "line2.0", "\r", "line2.1", "\n", "line3", "\n"
            ]
        );
        assert_eq!(output, b"fatal: some error message\ncontinues\n");
        insta::assert_debug_snapshot!(callback.progress, @"
        [
            GitProgress {
                deltas: (
                    12,
                    24,
                ),
                objects: (
                    0,
                    0,
                ),
                counted_objects: (
                    0,
                    0,
                ),
                compressed_objects: (
                    0,
                    0,
                ),
            },
        ]
        ");

        // without last newline
        let (output, callback) = read(sample.as_bytes().trim_end());
        assert_eq!(
            callback.remote_sideband,
            [
                "line1", "\n", "line2.0", "\r", "line2.1", "\n", "line3", "\n"
            ]
        );
        assert_eq!(output, b"fatal: some error message\ncontinues");
    }

    #[test]
    fn test_read_progress_line() {
        assert_eq!(read_progress_line(b"(42/100)\r"), Some((42, 100)));
        assert_eq!(read_progress_line(b"(0/1000)\r"), Some((0, 1000)));
        assert_eq!(read_progress_line(b"(420/100)\r"), None);
        assert_eq!(
            read_progress_line(b"remote: this is something else\n"),
            None
        );
        assert_eq!(read_progress_line(b"fatal: this is a git error\n"), None);
    }

    #[test]
    fn test_parse_unknown_option() {
        assert_eq!(
            parse_unknown_option(b"unknown option: --abc").unwrap(),
            "abc".to_string()
        );
        assert_eq!(
            parse_unknown_option(b"error: unknown option `abc'").unwrap(),
            "abc".to_string()
        );
        assert!(parse_unknown_option(b"error: unknown option: 'abc'").is_none());
    }

    #[test]
    fn test_initial_overall_progress_is_zero() {
        assert_eq!(GitProgress::default().overall(), 0.0);
    }
}

#[cfg(all(test, feature = "git-network"))]
mod credential_tests {
    use super::*;

    #[test]
    fn system_git_credentials_roundtrip() {
        let directory = tempfile::tempdir().unwrap();
        let git_dir = directory.path().join("repo");
        gix::ThreadSafeRepository::init(&git_dir, gix::create::Kind::Bare, Default::default())
            .unwrap();
        let storage = directory.path().join("credentials");
        let mut config = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(git_dir.join("credential-config"))
            .unwrap();
        use std::io::Write as _;
        writeln!(
            config,
            "\n[credential]\nhelper =\nhelper = store --file={}\nuseHttpPath = true",
            storage.display()
        )
        .unwrap();
        let mut main_config = std::fs::OpenOptions::new()
            .append(true)
            .open(git_dir.join("config"))
            .unwrap();
        writeln!(main_config, "\n[include]\npath = credential-config").unwrap();
        let context = GitSubprocessContext::new(
            git_dir,
            GitSubprocessOptions {
                executable_path: "git".into(),
                environment: [
                    ("GIT_TERMINAL_PROMPT".into(), "0".into()),
                    ("GIT_ASKPASS".into(), "".into()),
                    ("SSH_ASKPASS".into(), "".into()),
                    ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                    (
                        "GIT_CONFIG_GLOBAL".into(),
                        directory.path().join("absent").into_os_string(),
                    ),
                ]
                .into_iter()
                .collect(),
            },
        );
        use gix::credentials::helper::Action;
        use gix::credentials::helper::NextAction;
        use gix::credentials::protocol::Context;
        let credential = Context {
            protocol: Some("https".into()),
            host: Some("credential.invalid".into()),
            path: Some("project".into()),
            username: Some("fixture".into()),
            password: Some("test-only-password".into()),
            ..Default::default()
        };
        context
            .credentials(NextAction::from(credential).store())
            .unwrap();
        assert!(
            context
                .credentials(Action::get_for_url("https://credential.invalid/other"))
                .is_err()
        );
        let obtained = context
            .credentials(Action::get_for_url("https://credential.invalid/project"))
            .unwrap()
            .unwrap();
        assert_eq!(obtained.identity.username, "fixture");
        assert_eq!(obtained.identity.password, "test-only-password");
        context.credentials(obtained.next.erase()).unwrap();
        assert!(
            context
                .credentials(Action::get_for_url("https://credential.invalid/project"))
                .is_err()
        );
    }
}

pub(crate) fn output(mut command: Command) -> Result<Vec<u8>, GitSubprocessError> {
    let output = command
        .output()
        .map_err(|err| GitSubprocessError::External(format!("{err:#?}")))?;
    if !output.status.success() {
        return Err(GitSubprocessError::External(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(output.stdout)
}
