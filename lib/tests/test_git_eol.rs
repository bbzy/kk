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

use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use jj_lib::backend::TreeValue;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::eol::EolConversionMode;
use jj_lib::eol::EolInspector;
use jj_lib::eol::EolSettings;
use jj_lib::fsmonitor::FsmonitorSettings;
use jj_lib::git::get_git_backend;
use jj_lib::lfs::Pointer;
use jj_lib::local_working_copy::TreeState;
use jj_lib::local_working_copy::TreeStateSettings;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::settings::UserSettings;
use jj_lib::working_copy::SnapshotOptions;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::commit_with_tree;
use testutils::repo_path;

fn read_blob(tree: &MergedTree, name: &str) -> Vec<u8> {
    let path = repo_path(name);
    let value = tree.path_value(path).block_on().unwrap();
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected file {name}");
    };
    testutils::read_file(tree.store(), path, id)
}

fn reload(work: &mut TestWorkspace, settings: &UserSettings) -> TestResult {
    work.workspace = work.env.load_workspace(settings, work.workspace.workspace_root())?;
    work.repo = work.workspace.repo_loader().load_at_head(Some(work.workspace.workspace_name())).block_on()?;
    Ok(())
}

fn configure_git(work: &mut TestWorkspace, config: &str) -> TestResult {
    let path = get_git_backend(work.repo.store())?
        .git_repo_path()
        .join("config");
    let mut contents = fs::read_to_string(&path)?;
    contents.push_str(config);
    fs::write(path, contents)?;
    let settings = work.repo.settings().clone();
    reload(work, &settings)
}

fn configure(work: &mut TestWorkspace, mode: &str, eol: &str) -> TestResult {
    let mut config = testutils::base_user_config();
    config.add_layer(ConfigLayer::parse(
        ConfigSource::Repo,
        &format!("[working-copy]\neol-conversion = {mode:?}\ncheckout-eol = {eol:?}\n"),
    )?);
    reload(work, &UserSettings::from_config_and_home_dir(config, None)?)
}

fn monitored_snapshot(
    work: &TestWorkspace,
    state_path: &Path,
    settings: &TreeStateSettings,
    changed_files: &[&str],
) -> TestResult<TreeState> {
    let settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: changed_files.iter().map(Into::into).collect(),
        },
        ..settings.clone()
    };
    let mut state = TreeState::load(
        work.repo.store().clone(),
        work.workspace.workspace_root().to_owned(),
        state_path.to_owned(),
        &settings,
    )?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    state.save()?;
    Ok(state)
}

#[test_case(TestRepoBackend::Git; "git")]
#[test_case(TestRepoBackend::Simple; "simple")]
fn test_fsmonitor_attribute_changes_rescan_affected_directory(
    backend: TestRepoBackend,
) -> TestResult {
    let work = TestWorkspace::init_with_backend(backend);
    let root = work.workspace.workspace_root();
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/.gitattributes"), "* -text\n")?;
    fs::write(root.join("nested/file"), b"a\r\n")?;
    fs::write(root.join("other"), b"unchanged\r\n")?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    monitored_snapshot(
        &work,
        &state_path,
        &settings,
        &["nested/.gitattributes", "nested/file", "other"],
    )?;
    // Settle the recorded-attribute fallback before testing incremental events.
    monitored_snapshot(&work, &state_path, &settings, &[])?;
    fs::write(root.join("other"), "not reported by the monitor\n")?;
    let path = root.join("nested/.gitattributes");
    let old_mtime = fs::metadata(&path)?.modified()?;
    fs::write(&path, "* text \n")?;
    fs::File::options()
        .write(true)
        .open(path)?
        .set_times(fs::FileTimes::new().set_modified(old_mtime))?;
    let state = monitored_snapshot(&work, &state_path, &settings, &["nested/.gitattributes"])?;
    assert_eq!(
        read_blob(state.current_tree(), "nested/.gitattributes"),
        b"* text \n"
    );
    assert_eq!(read_blob(state.current_tree(), "nested/file"), b"a\n");
    assert_eq!(read_blob(state.current_tree(), "other"), b"unchanged\r\n");
    Ok(())
}

#[test_case(".gitattributes"; "root")]
#[test_case("nested/.gitattributes"; "nested")]
fn test_fsmonitor_attribute_comment_does_not_rescan_subtree(attributes: &str) -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root();
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join(attributes), "* -text\n")?;
    fs::write(root.join("nested/unreported"), b"before\r\n")?;
    fs::write(root.join("nested/reported"), b"before\r\n")?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    monitored_snapshot(
        &work,
        &state_path,
        &settings,
        &[attributes, "nested/unreported", "nested/reported"],
    )?;
    monitored_snapshot(&work, &state_path, &settings, &[])?;

    let comment = b"# Keep checkout bytes\n* -text\n";
    fs::write(root.join(attributes), comment)?;
    fs::write(
        root.join("nested/unreported"),
        "outside the notification batch\n",
    )?;
    fs::write(root.join("nested/reported"), "reported change\n")?;
    let state = monitored_snapshot(
        &work,
        &state_path,
        &settings,
        &[attributes, "nested/reported"],
    )?;
    assert_eq!(read_blob(state.current_tree(), attributes), comment);
    assert_eq!(
        read_blob(state.current_tree(), "nested/reported"),
        b"reported change\n"
    );
    assert_eq!(
        read_blob(state.current_tree(), "nested/unreported"),
        b"before\r\n"
    );

    let next = monitored_snapshot(&work, &state_path, &settings, &[])?;
    assert_eq!(
        next.current_tree().tree_ids(),
        state.current_tree().tree_ids()
    );
    Ok(())
}

#[test]
fn test_fsmonitor_attribute_replacement_retries_subtree() -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root();
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    let attributes = root.join(".gitattributes");
    fs::write(&attributes, "file -text\n")?;
    fs::write(root.join("file"), b"contents\r\n")?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    monitored_snapshot(&work, &state_path, &settings, &[".gitattributes", "file"])?;
    monitored_snapshot(&work, &state_path, &settings, &[])?;
    fs::write(&attributes, "# comment\nfile -text\n")?;

    let settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: vec![".gitattributes".into()],
        },
        ..settings
    };
    let mut state = TreeState::load(
        work.repo.store().clone(),
        root.to_owned(),
        state_path.clone(),
        &settings,
    )?;
    let replaced = AtomicBool::new(false);
    let progress = |path: &RepoPath| {
        if path == repo_path(".gitattributes") && !replaced.swap(true, Ordering::Relaxed) {
            fs::write(&attributes, "file text\n").unwrap();
        }
    };
    let options = SnapshotOptions {
        progress: Some(&progress),
        ..testutils::empty_snapshot_options()
    };
    state.snapshot(&options).block_on()?;
    assert!(replaced.into_inner());
    assert_eq!(
        read_blob(state.current_tree(), ".gitattributes"),
        b"file text\n"
    );
    assert_eq!(read_blob(state.current_tree(), "file"), b"contents\n");

    let settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::None,
        ..settings
    };
    let mut full = TreeState::load(
        work.repo.store().clone(),
        root.to_owned(),
        state_path,
        &settings,
    )?;
    full.snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    assert_eq!(
        state.current_tree().tree_ids(),
        full.current_tree().tree_ids()
    );
    Ok(())
}

#[test]
fn test_fsmonitor_directory_replacement_removes_nested_attributes() -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root();
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    fs::write(nested.join(".gitattributes"), "* -text\n")?;
    fs::write(nested.join("file"), "original")?;
    fs::write(root.join("outside"), "ordinary")?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    monitored_snapshot(
        &work,
        &state_path,
        &settings,
        &["nested/.gitattributes", "nested/file", "outside"],
    )?;
    fs::remove_dir_all(&nested)?;
    fs::write(&nested, "replacement")?;
    fs::write(root.join("outside"), "updated ordinary file")?;
    let state = monitored_snapshot(
        &work,
        &state_path,
        &settings,
        &["nested", "nested/.gitattributes", "nested/file", "outside"],
    )?;
    assert_eq!(read_blob(state.current_tree(), "nested"), b"replacement");
    assert!(
        state
            .current_tree()
            .path_value(repo_path("nested/.gitattributes"))
            .block_on()?
            .is_absent()
    );
    assert_eq!(
        read_blob(state.current_tree(), "outside"),
        b"updated ordinary file"
    );
    Ok(())
}

#[test_case(TestRepoBackend::Git, false; "git eol")]
#[test_case(TestRepoBackend::Simple, false; "simple eol")]
#[test_case(TestRepoBackend::Git, true; "git lfs")]
fn test_fsmonitor_file_edit_uses_sparse_ancestor_attributes(
    backend: TestRepoBackend,
    lfs: bool,
) -> TestResult {
    let work = TestWorkspace::init_with_backend(backend);
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    let mut state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    state
        .set_sparse_patterns(vec![repo_path("nested/file").to_owned()])
        .block_on()?;
    let root_attributes = if lfs {
        "[attr]convert filter=lfs\n"
    } else {
        "[attr]convert text\n"
    };
    let tree = testutils::create_tree(
        &work.repo,
        &[
            (repo_path(".gitattributes"), root_attributes),
            (repo_path("nested/.gitattributes"), "file convert\n"),
            (repo_path("nested/file"), "before\n"),
        ],
    );
    state.check_out(&tree).block_on()?;
    state.save()?;
    monitored_snapshot(&work, &state_path, &settings, &[])?;
    let root = work.workspace.workspace_root();
    assert!(!root.join(".gitattributes").exists());
    assert!(!root.join("nested/.gitattributes").exists());
    fs::write(root.join("nested/file"), b"after\r\n")?;
    let state = monitored_snapshot(&work, &state_path, &settings, &["nested/file"])?;
    let contents = read_blob(state.current_tree(), "nested/file");
    if lfs {
        assert_eq!(Pointer::parse(&contents).unwrap().size, 7);
    } else {
        assert_eq!(contents, b"after\n");
    }
    Ok(())
}

#[test_case(TestRepoBackend::Git; "git")]
#[test_case(TestRepoBackend::Simple; "simple")]
fn test_fsmonitor_eol_setting_changes_without_events(backend: TestRepoBackend) -> TestResult {
    let work = TestWorkspace::init_with_backend(backend);
    let root = work.workspace.workspace_root();
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    fs::write(root.join("file"), b"a\r\n")?;
    let mut settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    monitored_snapshot(&work, &state_path, &settings, &["file"])?;
    for (mode, expected) in [
        (EolConversionMode::Input, b"a\n".as_slice()),
        (EolConversionMode::None, b"a\r\n".as_slice()),
    ] {
        settings.eol_conversion_mode = mode;
        let state = monitored_snapshot(&work, &state_path, &settings, &[])?;
        assert_eq!(read_blob(state.current_tree(), "file"), expected);
    }
    let mut state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    let (dirty, _) = state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    assert!(!dirty);
    Ok(())
}

#[test_case(false; "info attributes")]
#[test_case(true; "global attributes")]
fn test_fsmonitor_ignores_external_lfs_changes_without_events(global: bool) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let attributes = if global {
        let path = work.env.root().join("global-attributes");
        configure_git(
            &mut work,
            &format!("\n[core]\nattributesFile={}\n", path.display()),
        )?;
        path
    } else {
        let info = get_git_backend(work.repo.store())?
            .git_repo_path()
            .join("info");
        fs::create_dir_all(&info)?;
        info.join("attributes")
    };
    let root = work.workspace.workspace_root();
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    let payload = b"payload\r\n";
    fs::write(root.join("file"), payload)?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    monitored_snapshot(&work, &state_path, &settings, &["file"])?;

    fs::write(&attributes, "file filter=lfs\n")?;
    let state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    assert_eq!(read_blob(state.current_tree(), "file"), payload);
    fs::remove_file(&attributes)?;
    let state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    assert_eq!(read_blob(state.current_tree(), "file"), payload);
    Ok(())
}

#[test_case(TestRepoBackend::Git, false; "git checkout")]
#[test_case(TestRepoBackend::Simple, false; "simple checkout")]
#[test_case(TestRepoBackend::Git, true; "git reset")]
#[test_case(TestRepoBackend::Simple, true; "simple reset")]
fn test_fsmonitor_sparse_recorded_attribute_changes(
    backend: TestRepoBackend,
    reset: bool,
) -> TestResult {
    let work = TestWorkspace::init_with_backend(backend);
    let state_path = work.env.root().join("attribute-state");
    fs::create_dir(&state_path)?;
    let settings = TreeStateSettings::try_from_user_settings(work.repo.settings())?;
    let mut state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    state
        .set_sparse_patterns(vec![repo_path("file").to_owned()])
        .block_on()?;
    let make_tree = |attributes| {
        testutils::create_tree(
            &work.repo,
            &[
                (repo_path(".gitattributes"), attributes),
                (repo_path("file"), "a\r\n"),
            ],
        )
    };
    state.check_out(&make_tree("file -text\n")).block_on()?;
    state.save()?;
    let mut state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\r\n");
    let new_tree = make_tree("file text\n");
    if reset {
        state.reset(&new_tree).block_on()?;
    } else {
        state.check_out(&new_tree).block_on()?;
    }
    state.save()?;
    assert!(
        !work
            .workspace
            .workspace_root()
            .join(".gitattributes")
            .exists()
    );
    let state = monitored_snapshot(&work, &state_path, &settings, &[])?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\n");
    Ok(())
}

#[test_case("git", "crlf", "", b"a\r\n", b"a\r\n"; "git alias preserves unmarked")]
#[test_case("attributes", "native", "text", b"a\n", if cfg!(windows) { b"a\r\n" } else { b"a\n" }; "native checkout")]
#[test_case("attributes", "lf", "", b"a\r\n", b"a\r\n"; "disabled unmarked")]
#[test_case("auto", "crlf", "", b"a\n", b"a\r\n"; "automatic crlf")]
#[test_case("auto", "lf", "", b"a\n", b"a\n"; "automatic lf")]
#[test_case("attributes", "crlf", "text", b"a\n", b"a\r\n"; "text uses checkout setting")]
#[test_case("auto", "crlf", "text eol=lf", b"a\n", b"a\n"; "attribute forces lf")]
#[test_case("auto", "lf", "eol=crlf", b"a\n", b"a\r\n"; "eol implies text")]
#[test_case("auto", "crlf", "-text eol=lf", b"a\r\n", b"a\r\n"; "binary overrides eol")]
#[test_case("attributes", "crlf", "text=auto", b"a\n", b"a\r\n"; "auto uses checkout setting")]
#[test_case("auto", "crlf", "text=auto eol=lf", b"a\n", b"a\n"; "auto attribute forces lf")]
#[test_case("attributes", "lf", "crlf=input", b"a\n", b"a\n"; "legacy git crlf attribute")]
fn test_git_eol_roundtrip(
    mode: &str,
    eol: &str,
    attributes: &str,
    stored: &[u8],
    checked_out: &[u8],
) -> TestResult {
    for backend in [TestRepoBackend::Git, TestRepoBackend::Simple] {
        let mut work = TestWorkspace::init_with_backend(backend);
        configure(&mut work, mode, eol)?;
        let root = work.workspace.workspace_root().to_owned();
        fs::write(root.join(".gitattributes"), format!("file {attributes}\n"))?;
        fs::write(root.join("file"), b"a\r\n")?;
        let tree = work.snapshot()?;
        assert_eq!(read_blob(&tree, "file"), stored);
        let commit = commit_with_tree(work.repo.store(), tree.clone());
        let empty = commit_with_tree(work.repo.store(), work.repo.store().empty_merged_tree());
        work.workspace
            .check_out(work.repo.op_id().clone(), None, &empty)
            .block_on()?;
        work.workspace
            .check_out(work.repo.op_id().clone(), None, &commit)
            .block_on()?;
        assert_eq!(fs::read(root.join("file"))?, checked_out);
        assert_tree_eq!(tree, work.snapshot()?);
    }
    Ok(())
}

#[test_case(TestRepoBackend::Git; "git") ]
#[test_case(TestRepoBackend::Simple; "simple") ]
fn test_git_eol_rules_change_without_content_changes(backend: TestRepoBackend) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(backend);
    let root = work.workspace.workspace_root().to_owned();
    fs::write(root.join("file"), b"a\r\n")?;
    let tree = work.snapshot()?;
    assert_eq!(read_blob(&tree, "file"), b"a\r\n");
    // Automatic conversion preserves existing CRLF blobs, like ordinary git add.
    configure(&mut work, "auto", "crlf")?;
    assert_eq!(read_blob(&work.snapshot()?, "file"), b"a\r\n");
    fs::write(root.join(".gitattributes"), "file text\n")?;
    let normalized = work.snapshot()?;
    assert_eq!(read_blob(&normalized, "file"), b"a\n");
    assert_eq!(fs::read(root.join("file"))?, b"a\r\n");
    assert_tree_eq!(normalized, work.snapshot()?);
    Ok(())
}

#[test]
fn test_git_eol_local_nested_global_macros_and_unspecified() -> TestResult {
    let mut work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root().to_owned();
    fs::create_dir(root.join("nested"))?;
    let global = work.env.root().join("attributes");
    fs::write(&global, "* -text\n")?;
    configure_git(
        &mut work,
        &format!(
            "\n[core]\nautocrlf=input\nattributesFile={}\n",
            global.display()
        ),
    )?;
    fs::write(
        root.join(".gitattributes"),
        "[attr]normalize text eol=lf\n*.txt normalize\n",
    )?;
    fs::write(root.join("nested/.gitattributes"), "*.txt -text\n")?;
    let info = get_git_backend(work.repo.store())?
        .git_repo_path()
        .join("info");
    fs::create_dir_all(&info)?;
    fs::write(info.join("attributes"), "nested/local.txt normalize\n")?;
    for path in ["plain", "root.txt", "nested/plain.txt", "nested/local.txt"] {
        fs::write(root.join(path), b"a\r\n")?;
    }
    let tree = work.snapshot()?;
    assert_eq!(read_blob(&tree, "plain"), b"a\r\n");
    assert_eq!(read_blob(&tree, "root.txt"), b"a\n");
    assert_eq!(read_blob(&tree, "nested/plain.txt"), b"a\r\n");
    assert_eq!(read_blob(&tree, "nested/local.txt"), b"a\r\n");
    // External EOL attributes never affect conversion, including after changes.
    fs::write(
        info.join("attributes"),
        "nested/plain.txt text\nplain !text\n",
    )?;
    let changed = work.snapshot()?;
    assert_eq!(read_blob(&changed, "nested/plain.txt"), b"a\r\n");
    assert_eq!(read_blob(&changed, "plain"), b"a\r\n");
    fs::write(&global, "* text\n")?;
    assert_eq!(read_blob(&work.snapshot()?, "plain"), b"a\r\n");
    fs::write(info.join("attributes"), "")?;
    assert_eq!(read_blob(&work.snapshot()?, "plain"), b"a\r\n");
    Ok(())
}

#[test_case(b"a\r\n\0", b"a\r\n\0"; "nul binary")]
#[test_case(b"a\r\r\n", b"a\r\r\n"; "lone cr binary")]
#[test_case(b"a\n\r\nb", b"a\n\nb"; "mixed text")]
#[test_case(b"", b""; "empty")]
#[test_case(b"a\r\nb", b"a\nb"; "unterminated")]
#[test_case(b"\x01\r\n", b"\x01\r\n"; "non printable binary")]
fn test_git_eol_auto_detection(input: &[u8], stored: &[u8]) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    configure(&mut work, "auto", "crlf")?;
    fs::write(work.workspace.workspace_root().join("file"), input)?;
    assert_eq!(read_blob(&work.snapshot()?, "file"), stored);
    Ok(())
}

#[test_case(TestRepoBackend::Git; "git") ]
#[test_case(TestRepoBackend::Simple; "simple") ]
fn test_git_eol_binary_beyond_probe_limit(backend: TestRepoBackend) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(backend);
    configure(&mut work, "auto", "crlf")?;
    let mut contents = b"text\r\n".repeat(3000);
    contents.push(0);
    fs::write(work.workspace.workspace_root().join("file"), &contents)?;
    assert_eq!(read_blob(&work.snapshot()?, "file"), contents);
    Ok(())
}

#[test_case("none", b"a\r\n"; "none")]
#[test_case("input", b"a\n"; "input")]
#[test_case("input-output", b"a\n"; "input output")]
fn test_git_eol_legacy_override(mode: &str, stored: &[u8]) -> TestResult {
    let mut config = testutils::base_user_config();
    config.add_layer(ConfigLayer::parse(
        ConfigSource::User,
        &format!("working-copy.eol-conversion = \"{mode}\""),
    )?);
    let settings = UserSettings::from_config_and_home_dir(config, None)?;
    let mut work = TestWorkspace::init_with_backend_and_settings(TestRepoBackend::Git, &settings);
    configure_git(&mut work, "\n[core]\nautocrlf=invalid\neol=invalid\n")?;
    fs::write(
        work.workspace.workspace_root().join(".gitattributes"),
        "file -text\n",
    )?;
    fs::write(work.workspace.workspace_root().join("file"), b"a\r\n")?;
    assert_eq!(read_blob(&work.snapshot()?, "file"), stored);
    Ok(())
}

#[test]
fn test_git_eol_invalid_config_is_ignored() -> TestResult {
    let mut work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    configure_git(&mut work, "\n[core]\nautocrlf=invalid\n")?;
    fs::write(work.workspace.workspace_root().join("file"), b"a\r\n")?;
    assert_eq!(read_blob(&work.snapshot()?, "file"), b"a\r\n");
    assert_eq!(
        fs::read(work.workspace.workspace_root().join("file"))?,
        b"a\r\n"
    );
    Ok(())
}

#[test]
fn test_git_eol_fsmonitor_invalidates_effective_policies() -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root().to_owned();
    let state_path = work.env.root().join("eol-state");
    fs::create_dir(&state_path)?;
    let settings = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: Vec::new(),
        },
        ..TreeStateSettings::try_from_user_settings(work.repo.settings())?
    };
    TreeState::init(
        work.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    fs::write(root.join("file"), b"a\r\n")?;
    let changed = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: vec!["file".into()],
        },
        ..settings.clone()
    };
    let mut state = TreeState::load(
        work.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &changed,
    )?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    state.save()?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\r\n");

    let info = get_git_backend(work.repo.store())?
        .git_repo_path()
        .join("info");
    fs::create_dir_all(&info)?;
    fs::write(info.join("attributes"), "file text\n")?;
    // No filesystem-monitor event: an external rule changed.
    state = TreeState::load(
        work.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    state.save()?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\r\n");

    fs::write(info.join("attributes"), "file -text\n")?;
    state = TreeState::load(
        work.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    state.save()?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\r\n");
    fs::write(root.join(".gitattributes"), "file text\n")?;
    fs::write(info.join("attributes"), "")?;
    let changed = TreeStateSettings {
        fsmonitor_settings: FsmonitorSettings::Test {
            changed_files: vec![".gitattributes".into()],
        },
        ..settings.clone()
    };
    state = TreeState::load(
        work.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &changed,
    )?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    state.save()?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\n");
    // A removed working attribute file initially falls back to the recorded
    // version. After its deletion is recorded, even a quiet monitor must see
    // that the fallback changed and restore raw CRLF storage.
    fs::remove_file(root.join(".gitattributes"))?;
    state = TreeState::load(
        work.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &changed,
    )?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    state.save()?;
    state = TreeState::load(work.repo.store().clone(), root, state_path, &settings)?;
    state
        .snapshot(&testutils::empty_snapshot_options())
        .block_on()?;
    assert_eq!(read_blob(state.current_tree(), "file"), b"a\r\n");

    Ok(())
}

#[test_case(TestRepoBackend::Git; "git") ]
#[test_case(TestRepoBackend::Simple; "simple") ]
fn test_git_eol_sparse_recorded_attributes(backend: TestRepoBackend) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(backend);
    let root = work.workspace.workspace_root().to_owned();
    fs::write(root.join(".gitattributes"), "file text eol=crlf\n")?;
    fs::write(root.join("file"), b"a\r\n")?;
    let tree = work.snapshot()?;
    let mut locked = work.workspace.start_working_copy_mutation().block_on()?;
    locked
        .locked_wc()
        .set_sparse_patterns(vec![repo_path("file").to_owned()])
        .block_on()?;
    locked.finish(work.repo.op_id().clone()).block_on()?;
    assert!(!root.join(".gitattributes").exists());
    fs::write(root.join("file"), b"b\r\n")?;
    assert_eq!(read_blob(&work.snapshot()?, "file"), b"b\n");
    assert_eq!(read_blob(&tree, ".gitattributes"), b"file text eol=crlf\n");
    Ok(())
}

#[test_case(TestRepoBackend::Git; "git") ]
#[test_case(TestRepoBackend::Simple; "simple") ]
fn test_git_eol_conflict_materialization_and_resolution(backend: TestRepoBackend) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(backend);
    let root = work.workspace.workspace_root().to_owned();
    let root_id = work.repo.store().root_commit_id().clone();
    let mut tx = work.repo.start_transaction();
    let left = testutils::create_tree(
        &work.repo,
        &[
            (repo_path(".gitattributes"), "file.txt text eol=crlf\n"),
            (repo_path("file.txt"), "left\n"),
        ],
    );
    let left = tx
        .repo_mut()
        .new_commit(vec![root_id.clone()], left)
        .write_unwrap();
    let right = testutils::create_tree(
        &work.repo,
        &[
            (repo_path(".gitattributes"), "file.txt text eol=crlf\n"),
            (repo_path("file.txt"), "right\n"),
        ],
    );
    let right = tx
        .repo_mut()
        .new_commit(vec![root_id], right)
        .write_unwrap();
    work.repo = tx.commit("test EOL parents").block_on()?;
    let tree = merge_commit_trees(&*work.repo, &[left, right]).block_on()?;
    let merge = commit_with_tree(work.repo.store(), tree.clone());
    work.workspace
        .check_out(work.repo.op_id().clone(), None, &merge)
        .block_on()?;
    let contents = fs::read(root.join("file.txt"))?;
    assert!(contents.windows(2).any(|pair| pair == b"\r\n"));
    for (position, byte) in contents.iter().enumerate() {
        if *byte == b'\n' {
            assert!(position > 0 && contents[position - 1] == b'\r');
        }
    }
    assert_tree_eq!(tree, work.snapshot()?);
    let inspector = EolInspector::load(
        &root,
        &tree,
        &tree,
        EolSettings::from_settings(work.repo.settings())?,
    )
    .block_on()?;
    let inspection = inspector.inspect(repo_path("file.txt")).block_on()?;
    assert_eq!(inspection.recorded, "conflict");
    assert_eq!(inspection.checkout, "unavailable(conflict)");
    assert_eq!(inspection.working, "crlf");
    fs::write(root.join("file.txt"), b"resolved\r\n")?;
    let resolved = work.snapshot()?;
    assert_eq!(read_blob(&resolved, "file.txt"), b"resolved\n");
    assert_tree_eq!(resolved, work.snapshot()?);
    Ok(())
}

#[test_case(TestRepoBackend::Git; "git")]
#[test_case(TestRepoBackend::Simple; "simple")]
fn test_eol_inspection_uses_actual_working_tree_for_auto_protection(
    backend: TestRepoBackend,
) -> TestResult {
    let mut work = TestWorkspace::init_with_backend(backend);
    let root = work.workspace.workspace_root().to_owned();
    fs::write(root.join("file"), b"a\r\n")?;
    let current = work.snapshot()?;
    let selected = testutils::create_tree(&work.repo, &[(repo_path("file"), "other\n")]);
    configure(&mut work, "auto", "lf")?;
    let inspector = EolInspector::load(
        &root,
        &selected,
        &current,
        EolSettings::from_settings(work.repo.settings())?,
    )
    .block_on()?;
    let inspection = inspector.inspect(repo_path("file")).block_on()?;
    assert_eq!(inspection.recorded, "lf");
    assert_eq!(inspection.working, "crlf");
    assert_eq!(inspection.snapshot, "preserve(recorded-crlf)");
    assert_eq!(read_blob(&work.snapshot()?, "file"), b"a\r\n");
    Ok(())
}

#[test]
fn test_eol_and_lfs_ignore_external_overrides() -> TestResult {
    let mut work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root().to_owned();
    fs::write(root.join(".gitattributes"), "file filter=lfs text eol=lf\n")?;
    let info = get_git_backend(work.repo.store())?
        .git_repo_path()
        .join("info");
    fs::create_dir_all(&info)?;
    fs::write(info.join("attributes"), "file -filter -text\n")?;
    fs::write(root.join("file"), b"a\r\n")?;
    // Hidden filters cannot override the project's LFS selection.
    assert!(Pointer::parse(&read_blob(&work.snapshot()?, "file")).is_some());
    fs::write(info.join("attributes"), "file filter=lfs text\n")?;
    let tree = work.snapshot()?;
    assert!(jj_lib::lfs::Pointer::parse(&read_blob(&tree, "file")).is_some());
    assert_eq!(fs::read(root.join("file"))?, b"a\r\n");
    Ok(())
}

#[test]
fn test_eol_inspection_submodules_are_not_applicable() -> TestResult {
    let work = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = work.workspace.workspace_root();
    let mut builder =
        jj_lib::merged_tree_builder::MergedTreeBuilder::new(work.repo.store().empty_merged_tree());
    builder.set_or_remove(
        repo_path("child").to_owned(),
        Some(TreeValue::GitSubmodule(
            work.repo.store().root_commit_id().clone(),
        )),
    );
    let tree = builder.write_tree().block_on()?;
    let inspector = EolInspector::load(
        root,
        &tree,
        &tree,
        EolSettings::from_settings(work.repo.settings())?,
    )
    .block_on()?;
    for loaded in [false, true] {
        if loaded {
            fs::create_dir(root.join("child"))?;
        }
        let inspection = inspector.inspect(repo_path("child")).block_on()?;
        assert_eq!(inspection.recorded, "submodule");
        assert_eq!(inspection.snapshot, "not-applicable");
        assert_eq!(inspection.checkout, "not-applicable");
    }
    Ok(())
}
