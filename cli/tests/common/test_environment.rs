// Copyright 2020 The Jujutsu Authors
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

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use bstr::BString;
use indoc::formatdoc;
use itertools::Itertools as _;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::default_backend_factories::default_working_copy_factories;
use jj_lib::git;
use jj_lib::git::GitImportStats;
use jj_lib::git::GitSettings;
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;
use jj_lib::workspace::Workspace;
use pollster::FutureExt as _;
use regex::Captures;
use regex::Regex;
use tempfile::TempDir;

use super::command_output::CommandOutput;
use super::command_output::CommandOutputString;
use super::fake_bisector_path;
use super::fake_diff_editor_path;
use super::fake_editor_path;
use super::to_toml_value;

pub struct TestEnvironment {
    _env_dir: TempDir,
    env_root: PathBuf,
    home_dir: PathBuf,
    tmp_dir: PathBuf,
    config_path: PathBuf,
    env_vars: HashMap<OsString, OsString>,
    paths_to_normalize: Vec<(PathBuf, String)>,
    config_file_number: RefCell<i64>,
    command_number: RefCell<i64>,
}

impl Default for TestEnvironment {
    fn default() -> Self {
        testutils::hermetic_git();

        let env_dir = testutils::new_temp_dir();
        let env_root = dunce::canonicalize(env_dir.path()).unwrap();
        let home_dir = env_root.join("home");
        std::fs::create_dir(&home_dir).unwrap();
        let tmp_dir = env_root.join("tmp");
        std::fs::create_dir(&tmp_dir).unwrap();
        let config_dir = env_root.join("config");
        std::fs::create_dir(&config_dir).unwrap();
        let env_vars = HashMap::new();
        let paths_to_normalize = [(env_root.clone(), "$TEST_ENV".to_string())]
            .into_iter()
            .collect();
        let env = Self {
            _env_dir: env_dir,
            env_root,
            home_dir,
            tmp_dir,
            config_path: config_dir,
            env_vars,
            paths_to_normalize,
            config_file_number: RefCell::new(0),
            command_number: RefCell::new(0),
        };
        // Use absolute timestamps in the operation log to make tests independent of the
        // current time.
        env.add_config(
            r#"
[template-aliases]
'format_time_range(time_range)' = 'time_range.start() ++ " - " ++ time_range.end()'

        "#,
        );

        env
    }
}

impl TestEnvironment {
    /// Returns test helper for the specified directory.
    ///
    /// The `root` path usually points to the workspace root, but it may be
    /// arbitrary path including non-existent directory.
    #[must_use]
    pub fn work_dir(&self, root: impl AsRef<Path>) -> TestWorkDir<'_> {
        let root = self.env_root.join(root);
        TestWorkDir { env: self, root }
    }

    /// Runs `jj args..` in the `current_dir`, returns the output.
    #[must_use = "either snapshot the output or assert the exit status with .success()"]
    pub fn run_jj_in<I>(&self, current_dir: impl AsRef<Path>, args: I) -> CommandOutput
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        self.work_dir(current_dir).run_jj(args)
    }

    /// Runs `jj` command with additional configuration, returns the output.
    #[must_use = "either snapshot the output or assert the exit status with .success()"]
    pub fn run_jj_with(
        &self,
        configure: impl FnOnce(&mut assert_cmd::Command) -> &mut assert_cmd::Command,
    ) -> CommandOutput {
        self.work_dir("").run_jj_with(configure)
    }

    /// Returns command builder to run `jj` in the test environment.
    ///
    /// Use `run_jj_with()` to run command within customized environment.
    #[must_use]
    pub fn new_jj_cmd(&self) -> assert_cmd::Command {
        assert_cmd::Command::from_std(self.new_jj_process())
    }

    /// Use the same environment for commands whose output must be read live.
    #[must_use]
    pub fn new_jj_process(&self) -> std::process::Command {
        // Cross-built runners can use a collected native executable instead of
        // the build host's compile-time path. Cargo's usual path remains default.
        let jj_path = crate::common::test_binary!("kk");
        let mut cmd = std::process::Command::new(jj_path);
        cmd.current_dir(&self.env_root);
        cmd.env_clear();
        cmd.env("COLUMNS", "100");
        cmd.env("RUST_BACKTRACE", "1");
        // We want to keep the "PATH" environment variable to allow accessing
        // executables like `git` from the PATH.
        cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default());
        cmd.env("HOME", &self.home_dir);
        if !cfg!(windows) {
            // Override TMPDIR so editor-* files won't be left in global /tmp.
            // https://doc.rust-lang.org/stable/std/env/fn.temp_dir.html
            cmd.env("TMPDIR", &self.tmp_dir);
        } else {
            // Ensure that our tests don't write to the real %USERPROFILE% or %APPDATA%.
            cmd.env("USERPROFILE", &self.home_dir);
            cmd.env("APPDATA", self.home_dir.join(".config"));
            // On Windows, "/tmp" mounted in Git Bash appears to be leaked to
            // other Git Bash processes running concurrently, so the TEMP path
            // has to be stable.
            cmd.env("TEMP", std::env::temp_dir());
        }
        // Prevent git.subprocess from reading outside git config
        cmd.env("GIT_CONFIG_SYSTEM", testutils::hermetic_git_config_path());
        cmd.env("GIT_CONFIG_GLOBAL", testutils::hermetic_git_config_path());
        for (i, (key, value)) in testutils::HERMETIC_GIT_CONFIGS.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key);
            cmd.env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        cmd.env(
            "GIT_CONFIG_COUNT",
            testutils::HERMETIC_GIT_CONFIGS.len().to_string(),
        );
        cmd.env("KK_CONFIG", &self.config_path);
        cmd.env("KK_USER", "Test User");
        cmd.env("KK_EMAIL", "test.user@example.com");
        cmd.env("KK_OP_HOSTNAME", "host.example.com");
        cmd.env("KK_OP_USERNAME", "test-username");
        cmd.env("KK_TZ_OFFSET_MINS", "660");
        // Coverage files should not pollute the working directory
        if let Some(cov_var) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", cov_var);
        }

        let mut command_number = self.command_number.borrow_mut();
        *command_number += 1;
        cmd.env("KK_RANDOMNESS_SEED", command_number.to_string());
        let base_ts: jiff::Timestamp = "2001-02-03T04:05:06+07:00".parse().unwrap();
        let zoned = base_ts
            .checked_add(jiff::SignedDuration::from_secs(*command_number))
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(7)));
        let timestamp_str = zoned.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string();
        cmd.env("KK_TIMESTAMP", &timestamp_str);
        cmd.env("KK_OP_TIMESTAMP", &timestamp_str);
        for (key, value) in &self.env_vars {
            cmd.env(key, value);
        }

        cmd
    }

    pub fn env_root(&self) -> &Path {
        &self.env_root
    }

    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    pub fn config_path(&self) -> &PathBuf {
        &self.config_path
    }

    pub fn first_config_file_path(&self) -> PathBuf {
        let config_file_number = 1;
        self.config_path
            .join(format!("config{config_file_number:04}.toml"))
    }

    pub fn last_config_file_path(&self) -> PathBuf {
        let config_file_number = self.config_file_number.borrow();
        self.config_path
            .join(format!("config{config_file_number:04}.toml"))
    }

    pub fn set_config_path(&mut self, config_path: impl Into<PathBuf>) {
        self.config_path = config_path.into();
    }

    pub fn add_config(&self, content: impl AsRef<[u8]>) {
        if self.config_path.is_file() {
            panic!("add_config not supported when config_path is a file");
        }
        // Concatenating two valid TOML files does not (generally) result in a valid
        // TOML file, so we create a new file every time instead.
        let mut config_file_number = self.config_file_number.borrow_mut();
        *config_file_number += 1;
        let config_file_number = *config_file_number;
        std::fs::write(
            self.config_path
                .join(format!("config{config_file_number:04}.toml")),
            content,
        )
        .unwrap();
    }

    pub fn add_env_var(&mut self, key: impl Into<OsString>, val: impl Into<OsString>) {
        self.env_vars.insert(key.into(), val.into());
    }

    pub fn add_paths_to_normalize(
        &mut self,
        path: impl Into<PathBuf>,
        replacement: impl Into<String>,
    ) {
        self.paths_to_normalize
            .push((path.into(), replacement.into()));
    }

    /// Sets up echo as a merge tool.
    ///
    /// Windows machines may not have the echo executable installed.
    pub fn set_up_fake_echo_merge_tool(&self) {
        let echo_path = crate::common::test_binary!("fake-echo");
        assert!(echo_path.is_file());
        let echo_path = to_toml_value(echo_path.to_str().unwrap());
        self.add_config(formatdoc!("merge-tools.fake-echo.program = {echo_path}"));
    }

    /// Sets up the fake bisection test command to read a script from the
    /// returned path
    pub fn set_up_fake_bisector(&mut self) -> PathBuf {
        self.add_paths_to_normalize(fake_bisector_path(), "$FAKE_BISECTOR_PATH");
        let bisection_script = self.env_root().join("bisection_script");
        std::fs::write(&bisection_script, "").unwrap();
        self.add_env_var("BISECTION_SCRIPT", &bisection_script);
        bisection_script
    }

    /// Sets up the fake editor to read an edit script from the returned path
    /// Also sets up the fake editor as a merge tool named "fake-editor"
    pub fn set_up_fake_editor(&mut self) -> PathBuf {
        let editor_path = to_toml_value(fake_editor_path());
        self.add_config(formatdoc! {r#"
            [ui]
            editor = {editor_path}
            merge-editor = "fake-editor"

            [merge-tools]
            fake-editor.program = {editor_path}
            fake-editor.merge-args = ["$output"]
        "#});
        let edit_script = self.env_root().join("edit_script");
        std::fs::write(&edit_script, "").unwrap();
        self.add_env_var("EDIT_SCRIPT", &edit_script);
        edit_script
    }

    /// Sets up the fake diff-editor to read an edit script from the returned
    /// path
    pub fn set_up_fake_diff_editor(&mut self) -> PathBuf {
        let diff_editor_path = to_toml_value(fake_diff_editor_path());
        self.add_config(formatdoc! {r#"
            ui.diff-editor = "fake-diff-editor"
            merge-tools.fake-diff-editor.program = {diff_editor_path}
        "#});
        let edit_script = self.env_root().join("diff_edit_script");
        std::fs::write(&edit_script, "").unwrap();
        self.add_env_var("DIFF_EDIT_SCRIPT", &edit_script);
        edit_script
    }

    #[must_use]
    fn normalize_output(&self, raw: String) -> CommandOutputString {
        let mut normalized = raw.replace("kk.exe", "kk");
        for (path, replacement) in &self.paths_to_normalize {
            let path = path.display().to_string();
            // Platform-native $TEST_ENV
            let regex = Regex::new(&format!(r"{}((:?[/\\]\S+)?)", regex::escape(&path))).unwrap();
            normalized = regex
                .replace_all(&normalized, |caps: &Captures| {
                    format!("{}{}", replacement, caps[1].replace('\\', "/"))
                })
                .to_string();
            // Slash-separated $TEST_ENV
            if cfg!(windows) {
                let regex = Regex::new(&regex::escape(&path.replace('\\', "/"))).unwrap();
                normalized = regex
                    .replace_all(&normalized, regex::NoExpand(replacement))
                    .to_string();
            }
        }
        CommandOutputString { raw, normalized }
    }

    /// Used before mutating operations to create more predictable commit ids
    /// and change ids in tests
    ///
    /// `test_env.advance_test_rng_seed_to_multiple_of(200_000)` can be inserted
    /// wherever convenient throughout your test. If desired, you can have
    /// "subheadings" with steps of (e.g.) 10_000, 500, 25.
    pub fn advance_test_rng_seed_to_multiple_of(&self, step: i64) {
        assert!(step > 0, "step must be >0, got {step}");
        let mut command_number = self.command_number.borrow_mut();
        *command_number = step * (*command_number / step) + step;
    }
}

/// Helper to execute `jj` or file operation in sub directory.
pub struct TestWorkDir<'a> {
    env: &'a TestEnvironment,
    root: PathBuf,
}

impl TestWorkDir<'_> {
    /// Path to the working directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the internal backing directory, or a standalone Git fixture's directory.
    pub fn git_dir(&self) -> PathBuf {
        let metadata = jj_lib::workspace::workspace_metadata_dir(&self.root);
        let pointer = metadata.join("repo");
        if pointer.is_file() {
            let target = std::fs::read_to_string(&pointer).unwrap();
            dunce::canonicalize(metadata.join(target.trim()))
                .unwrap()
                .join("store/git")
        } else if pointer.is_dir() {
            pointer.join("store/git")
        } else if self.root.join(".git").exists() {
            self.root.join(".git")
        } else if let Some((registry, module)) = self.managed_module() {
            registry.git_store_path(module).unwrap().join("git")
        } else {
            self.root.join(".git")
        }
    }

    /// Resolves a loaded module through its owner's placement registry. This
    /// inspects metadata only; it neither runs a child CLI nor snapshots files.
    pub fn managed_module(
        &self,
    ) -> Option<(
        jj_lib::submodule::managed::ManagedModules,
        jj_lib::metadata::Identity,
    )> {
        use jj_lib::metadata::{MetadataStore, ROOT};
        use jj_lib::submodule::managed::ManagedModules;

        if self.root.join(".kk").is_dir() {
            return None;
        }
        let owner_root = self
            .root
            .ancestors()
            .skip(1)
            .find(|path| path.join(".kk").is_dir())?;
        let metadata = owner_root.join(".kk");
        let locator = metadata.join("working_copy/owner");
        if !locator.is_file() {
            return None;
        }
        let workspace = std::fs::read(locator).unwrap().try_into().unwrap();
        let mut repository = metadata.join("repo");
        if repository.is_file() {
            let bytes = std::fs::read(&repository).unwrap();
            repository = metadata.join(jj_lib::file_util::path_from_bytes(&bytes).unwrap());
        }
        let store = MetadataStore::load(&repository.join("metadata.db"), false).unwrap();
        let registry = ManagedModules::new(
            repository,
            workspace,
            std::sync::Arc::new(store.session().unwrap()),
        );
        let mut directory = owner_root.to_owned();
        let mut module = ROOT;
        while directory != self.root {
            let next = registry
                .placements(module)
                .unwrap()
                .into_iter()
                .find(|(path, _)| {
                    self.root
                        .starts_with(directory.join(path.as_internal_file_string()))
                })?;
            directory.push(next.0.as_internal_file_string());
            module = next.1;
        }
        Some((registry, module))
    }

    /// Loads a fixture using the same resolved configuration and deterministic
    /// clock/RNG as its next CLI operation, without changing process environment.
    fn fixture_workspace(&self) -> Workspace {
        let count = *self.env.command_number.borrow();
        self.run_jj(["util", "snapshot"]).success();
        *self.env.command_number.borrow_mut() = count;

        let config = self
            .run_jj([
                "config",
                "list",
                "--include-defaults",
                "--template",
                r#"name ++ " = " ++ value ++ "\n""#,
            ])
            .success()
            .stdout
            .into_raw();
        let mut config_stack = StackedConfig::empty();
        config_stack.add_layer(ConfigLayer::parse(ConfigSource::User, &config).unwrap());
        let settings =
            UserSettings::from_config_and_home_dir(config_stack, Some(self.env.home_dir.clone()))
                .unwrap();
        jj_lib::default_backend_factories::default_workspace_loader_factory()
            .create(&self.root)
            .unwrap()
            .load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap()
    }

    /// Imports refs changed by fixture Git operations through the library.
    pub fn import_git_refs(&self) -> GitImportStats {
        let workspace = self.fixture_workspace();
        let repo = workspace.repo_loader().load_at_head(Some(workspace.workspace_name())).block_on().unwrap();
        let settings = repo.settings();
        let options = jj_cli::git_util::load_git_import_options(
            &jj_cli::ui::Ui::null(),
            &GitSettings::from_settings(settings).unwrap(),
            &settings.remote_settings().unwrap(),
        )
        .unwrap();
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(workspace.workspace_name());
        let stats = git::import_refs(tx.repo_mut(), &options)
            .block_on()
            .unwrap();
        tx.repo_mut().rebase_descendants().block_on().unwrap();
        if tx.repo().has_changes() {
            tx.commit("import fixture Git refs").block_on().unwrap();
        }
        if let Some(owner) = workspace.repo_loader().owner_metadata()
            && owner.has_pending_changes()
        {
            owner.commit().unwrap();
        }

        stats
    }

    /// Publishes fixture refs for tests that use this repository as a Git remote.
    pub fn publish_git_refs(&self) -> testutils::git::FixtureRefStats {
        let workspace = self.fixture_workspace();
        let repo = workspace.repo_loader().load_at_head(Some(workspace.workspace_name())).block_on().unwrap();
        testutils::git::publish_refs(repo.as_ref())
    }

    /// Seeds a converted fixture without adding a synthetic Git remote.
    pub fn seed_git_fixture_refs(&self) {
        let workspace = self.fixture_workspace();
        let repo = workspace.repo_loader().load_at_head(Some(workspace.workspace_name())).block_on().unwrap();
        let git_backend = git::get_git_backend(repo.store()).unwrap();
        let git_repo = git_backend.git_repo();
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(workspace.workspace_name());
        let mut commits = Vec::new();
        for (prefix, references) in [
            (
                "refs/heads/",
                git_repo.references().unwrap().local_branches().unwrap(),
            ),
            ("refs/tags/", git_repo.references().unwrap().tags().unwrap()),
        ] {
            for reference in references {
                let reference = reference.unwrap();
                let full_name = reference.name().as_bstr().to_string();
                let name = jj_lib::ref_name::RefName::new(&full_name[prefix.len()..]);
                let Ok(id) = reference.into_fully_peeled_id() else {
                    continue;
                };
                let id = jj_lib::backend::CommitId::from_bytes(id.as_bytes());
                if git_backend.import_head_commits([&id]).is_err() {
                    continue;
                }

                let commit = repo.store().get_commit(&id).unwrap();
                let target = jj_lib::op_store::RefTarget::normal(id);
                if prefix == "refs/heads/" {
                    tx.repo_mut().set_local_bookmark_target(name, target);
                } else {
                    tx.repo_mut().set_local_tag_target(name, target);
                }

                commits.push(commit);
            }
        }

        tx.repo_mut().add_heads(&commits).block_on().unwrap();
        tx.commit("seed fixture Git refs").block_on().unwrap();
        if let Some(owner) = workspace.repo_loader().owner_metadata()
            && owner.has_pending_changes()
        {
            owner.commit().unwrap();
        }
    }

    /// Imports an existing disposable Git fixture into internal bare storage.
    pub fn init_git_fixture(&self) -> CommandOutput {
        let git = gix::open(self.root.join(".git")).unwrap();
        let head = git.head_id().ok().map(|id| id.to_string());
        let object_hash = match git.object_hash() {
            gix::hash::Kind::Sha1 => "sha1",
            gix::hash::Kind::Sha256 => "sha256",
            _ => unreachable!("unsupported Git hash algorithm in fixture"),
        };
        drop(git);
        let backup = tempfile::tempdir_in(&self.env.tmp_dir).unwrap();
        std::fs::rename(self.root.join(".git"), backup.path().join("git")).unwrap();
        let output = self
            .run_jj(["init", "--object-hash", object_hash])
            .success();
        let count = *self.env.command_number.borrow();
        let git_path = self.git_dir();
        let result = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&git_path)
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(backup.path().join("git"))
            .arg("+refs/*:refs/*")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        for name in ["config", "HEAD"] {
            std::fs::copy(backup.path().join("git").join(name), git_path.join(name)).unwrap();
        }
        if backup.path().join("git/info/exclude").exists() {
            std::fs::create_dir_all(git_path.join("info")).unwrap();
            std::fs::copy(
                backup.path().join("git/info/exclude"),
                git_path.join("info/exclude"),
            )
            .unwrap();
        }
        let result = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&git_path)
            .args(["config", "core.bare", "true"])
            .output()
            .unwrap();
        assert!(result.status.success());
        drop(
            std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&git_path)
                .args(["config", "--unset", "core.worktree"])
                .output()
                .unwrap(),
        );
        self.seed_git_fixture_refs();
        self.import_git_refs();
        if let Some(head) = head {
            self.run_jj(["new", &head]).success();
        }
        *self.env.command_number.borrow_mut() = count;
        // Retarget sibling clone fixtures after relocating their source's Git data.
        for entry in std::fs::read_dir(&self.env.env_root).unwrap() {
            let entry = entry.unwrap();
            let peer_git = entry.path().join(".kk/repo/store/git");
            if peer_git == git_path || !peer_git.join("config").exists() {
                continue;
            }
            let result = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&peer_git)
                .args(["config", "--get-regexp", r"^remote\..*\.url$"])
                .output()
                .unwrap();
            for line in String::from_utf8(result.stdout).unwrap().lines() {
                if let Some((key, value)) = line.split_once(' ')
                    && (Path::new(value) == self.root || Path::new(value) == self.root.join(".git"))
                {
                    let result = std::process::Command::new("git")
                        .arg("--git-dir")
                        .arg(&peer_git)
                        .args(["config", key])
                        .arg(&git_path)
                        .output()
                        .unwrap();
                    assert!(result.status.success());
                }
            }
        }
        output
    }

    /// Publishes fixture refs without consuming a random seed for a data change.
    pub fn export_git_refs(&self) {
        let count = *self.env.command_number.borrow();
        self.publish_git_refs();
        *self.env.command_number.borrow_mut() = count;
    }

    /// Runs `jj args..` in the working directory, returns the output.
    #[must_use = "either snapshot the output or assert the exit status with .success()"]
    pub fn run_jj<I>(&self, args: I) -> CommandOutput
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        self.run_jj_with(|cmd| cmd.args(args))
    }

    /// Runs `jj` command with additional configuration, returns the output.
    #[must_use = "either snapshot the output or assert the exit status with .success()"]
    pub fn run_jj_with(
        &self,
        configure: impl FnOnce(&mut assert_cmd::Command) -> &mut assert_cmd::Command,
    ) -> CommandOutput {
        let env = &self.env;
        let mut cmd = env.new_jj_cmd();
        let output = configure(cmd.current_dir(&self.root)).output().unwrap();
        CommandOutput {
            stdout: env.normalize_output(String::from_utf8(output.stdout).unwrap()),
            // Timing depends on host load. Keep the original stderr for progress
            // assertions, including those made before the process finishes.
            stderr: env
                .normalize_output(String::from_utf8(output.stderr).unwrap())
                .normalize_with(|text| {
                    if !text.contains("[progress] ") {
                        return text;
                    }
                    text.split_inclusive('\n')
                        .filter(|line| {
                            !(line.starts_with("[progress] ") && line.contains(", elapsed "))
                        })
                        .collect()
                }),
            status: output.status,
        }
    }

    /// Reads the current operation id without resolving divergence nor
    /// snapshotting. `TestWorkDir` must be at the workspace root.
    #[track_caller]
    pub fn current_operation_id(&self) -> String {
        let metadata_dir = self.root().join(".kk");
        let mut repository = metadata_dir.join("repo");
        if repository.is_file() {
            let bytes = std::fs::read(&repository).unwrap();
            repository = metadata_dir.join(jj_lib::file_util::path_from_bytes(&bytes).unwrap());
        }
        if repository.join("metadata.db").is_file() {
            use jj_lib::metadata::{MetadataStore, ROOT};

            let store = MetadataStore::load(&repository.join("metadata.db"), false).unwrap();
            let keys = store
                .snapshot()
                .unwrap()
                .record_keys(ROOT, ROOT, "op-heads", b"")
                .unwrap();
            return jj_lib::hex_util::encode_hex(
                &keys
                    .into_iter()
                    .exactly_one()
                    .expect("divergence not supported"),
            );
        }
        let heads_dir = repository.join("op_heads/heads");
        let head_entry = heads_dir
            .read_dir()
            .expect("TestWorkDir must point to the workspace root")
            .exactly_one()
            .expect("divergence not supported")
            .unwrap();
        head_entry.file_name().into_string().unwrap()
    }

    /// Returns test helper for the specified sub directory.
    #[must_use]
    pub fn dir(&self, path: impl AsRef<Path>) -> Self {
        let env = self.env;
        let root = self.root.join(path);
        TestWorkDir { env, root }
    }

    #[track_caller]
    pub fn create_dir(&self, path: impl AsRef<Path>) -> Self {
        let dir = self.dir(path);
        std::fs::create_dir(&dir.root).unwrap();
        dir
    }

    #[track_caller]
    pub fn create_dir_all(&self, path: impl AsRef<Path>) -> Self {
        let dir = self.dir(path);
        std::fs::create_dir_all(&dir.root).unwrap();
        dir
    }

    #[track_caller]
    pub fn remove_dir_all(&self, path: impl AsRef<Path>) {
        std::fs::remove_dir_all(self.root.join(path)).unwrap();
    }

    #[track_caller]
    pub fn remove_file(&self, path: impl AsRef<Path>) {
        std::fs::remove_file(self.root.join(path)).unwrap();
    }

    #[track_caller]
    pub fn read_file(&self, path: impl AsRef<Path>) -> BString {
        std::fs::read(self.root.join(path)).unwrap().into()
    }

    #[track_caller]
    pub fn write_file(&self, path: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
        let path = path.as_ref();
        if let Some(dir) = path.parent() {
            self.create_dir_all(dir);
        }
        std::fs::write(self.root.join(path), contents).unwrap();
    }
}
