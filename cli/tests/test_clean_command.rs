// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::common::TestEnvironment;

fn metadata_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file() && entry.file_name() != "maintenance.lock")
        // SQLite readers update the transient WAL index. Compare the database
        // and WAL themselves, along with all other persistent metadata.
        .filter(|entry| !entry.path().ends_with("repo/metadata.db-shm"))
        .map(|entry| {
            (
                entry.path().strip_prefix(root).unwrap().to_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn test_clean_preview_and_delete_without_git_or_snapshot() {
    let env = TestEnvironment::default();
    env.run_jj_with(|cmd| cmd.env("PATH", "").args(["init", "repo"]))
        .success();
    let work = env.work_dir("repo");
    work.write_file("tracked", "original");
    work.write_file("payload", "LFS payload");
    work.write_file(".gitattributes", "payload filter=lfs\n");
    work.run_jj(["status"]).success();
    work.write_file(".gitignore", "out/\ntracked\npayload\n");
    work.write_file("tracked", "local edits");
    work.write_file("payload", "local LFS edits");
    work.write_file("new", "not snapshotted");
    work.create_dir_all("out/empty");
    work.write_file("out/file", "generated");
    let before = metadata_files(&work.root().join(".kk"));

    let preview = work
        .run_jj_with(|cmd| cmd.env("PATH", "").args(["clean", "-n"]))
        .success();
    insta::assert_snapshot!(preview.clone().normalize_backslash(), @r#"
    Would remove "out"
    [EOF]
    "#);
    assert!(work.root().join("out/file").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);

    let removed = work
        .run_jj_with(|cmd| cmd.env("PATH", "").arg("clean"))
        .success();
    assert_eq!(
        removed.stdout.raw(),
        preview.stdout.raw().replace("Would remove", "Removed")
    );
    assert!(!work.root().join("out").exists());
    assert_eq!(
        fs::read_to_string(work.root().join("tracked")).unwrap(),
        "local edits"
    );
    assert_eq!(
        fs::read_to_string(work.root().join("payload")).unwrap(),
        "local LFS edits"
    );
    assert!(work.root().join("new").exists());
    assert!(work.root().join(".gitignore").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
    assert!(work.run_jj(["clean"]).success().stdout.raw().is_empty());
}

#[test]
fn test_clean_cwd_filesets_and_repository_selection() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitignore", "*.tmp\n*.cache\n");
    work.create_dir_all("sub");
    work.write_file("top.tmp", "generated");
    work.write_file("sub/a.tmp", "generated");
    work.write_file("sub/keep.tmp", "keep");
    work.write_file("sub/b.cache", "generated");
    work.write_file("sub/.gitignore", "!keep.tmp\n");
    work.dir("sub").run_jj(["clean", "glob:*.tmp"]).success();
    assert!(!work.root().join("sub/a.tmp").exists());
    assert!(work.root().join("top.tmp").exists());
    assert!(work.root().join("sub/b.cache").exists());
    work.dir("sub").run_jj(["clean"]).success();
    assert!(!work.root().join("sub/b.cache").exists());
    assert!(work.root().join("top.tmp").exists());
    assert!(work.root().join("sub/keep.tmp").exists());
    env.run_jj_in(".", ["-R", "repo", "clean"]).success();
    assert!(!work.root().join("top.tmp").exists());
    assert!(work.root().join("sub/keep.tmp").exists());
}

#[test]
fn test_clean_sparse_ignores_and_recorded_files() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.create_dir_all("outside");
    work.write_file("outside/tracked.tmp", "tracked");
    work.run_jj(["status"]).success();
    work.write_file(".gitignore", "*.tmp\n");
    work.run_jj(["sparse", "set", "--clear", "--add", "included"])
        .success();
    assert!(!work.root().join(".gitignore").exists());
    work.create_dir_all("outside");
    work.write_file("outside/tracked.tmp", "keep local content");
    work.write_file("outside/new.tmp", "remove");
    let before = metadata_files(&work.root().join(".kk"));
    work.run_jj(["clean"]).success();
    assert!(!work.root().join("outside/new.tmp").exists());
    assert_eq!(
        fs::read_to_string(work.root().join("outside/tracked.tmp")).unwrap(),
        "keep local content"
    );
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
}

#[test]
fn test_clean_ignores_backend_excludes_without_git() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    fs::create_dir_all(work.git_dir().join("info")).unwrap();
    fs::write(work.git_dir().join("info/exclude"), "*.tmp\n").unwrap();
    work.write_file("file.tmp", "keep");
    work.write_file("keep.tmp", "keep");
    work.write_file(".gitignore", "!keep.tmp\n");
    work.run_jj_with(|cmd| cmd.env("PATH", "").arg("clean"))
        .success();
    assert!(work.root().join("file.tmp").exists());
    assert!(work.root().join("keep.tmp").exists());
}

#[test]
fn test_clean_rejects_incompatible_modes_and_unrequested_flags() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitignore", "file\n");
    work.write_file("file", "keep");
    let before = metadata_files(&work.root().join(".kk"));
    for flag in [
        "--at-op=@",
        "--no-integrate-operation",
        "--ignore-working-copy",
        "-x",
        "-X",
        "--all",
        "-f",
        "-d",
    ] {
        assert!(!work.run_jj(["clean", flag]).status.success(), "{flag}");
    }
    work.run_jj(["--ignore-working-copy", "clean", "-n"])
        .success();
    assert!(work.root().join("file").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
}

#[test]
fn test_clean_rejects_stale_workspace_without_updating_it() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("tracked", "keep");
    work.write_file(".gitignore", "*.tmp\n");
    work.run_jj(["status"]).success();
    work.run_jj(["--ignore-working-copy", "file", "delete", "tracked"])
        .success();
    work.write_file("file.tmp", "keep");
    let before = metadata_files(&work.root().join(".kk"));
    let output = work.run_jj(["clean"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("stale"));
    assert!(work.root().join("file.tmp").exists());
    assert!(work.root().join("tracked").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
}

#[test]
fn test_clean_does_not_merge_operations() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitignore", "*.tmp\n");
    work.run_jj(["status"]).success();
    let operation = work.current_operation_id();
    work.run_jj(["describe", "-m", "one"]).success();
    work.run_jj(["--at-operation", &operation, "describe", "-m", "two"])
        .success();
    work.write_file("file.tmp", "keep");
    let before = metadata_files(&work.root().join(".kk"));
    let output = work.run_jj(["clean"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("single operation head"));
    assert!(work.root().join("file.tmp").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
}

#[test]
fn test_clean_nested_repositories_are_preserved_even_when_selected() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitignore", "out/\n.kk/\n");
    work.create_dir_all("out/child");
    work.run_jj(["init", "out/child"]).success();
    work.write_file("out/child/local", "keep");
    work.write_file("out/extra", "remove");
    let before = metadata_files(&work.root().join(".kk"));
    let child_before = metadata_files(&work.root().join("out/child/.kk"));
    work.run_jj(["clean", "out", ".kk"]).success();
    assert!(!work.root().join("out/extra").exists());
    assert!(work.root().join("out/child/local").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
    assert_eq!(
        metadata_files(&work.root().join("out/child/.kk")),
        child_before
    );
}

#[cfg(unix)]
#[test]
fn test_clean_does_not_follow_ignore_file_or_directory_links() {
    use std::os::unix::fs::symlink;

    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let outside = env.env_root().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("rules"), "*\n").unwrap();
    symlink(outside.join("rules"), work.root().join(".gitignore")).unwrap();
    work.write_file("keep", "keep");
    work.run_jj(["clean"]).success();
    assert!(work.root().join("keep").exists());
    fs::remove_file(work.root().join(".gitignore")).unwrap();
    work.write_file(".gitignore", "link\n");
    symlink(&outside, work.root().join("link")).unwrap();
    work.run_jj(["clean", "link/rules"]).success();
    assert!(outside.join("rules").exists());
    work.run_jj(["clean", "link"]).success();
    assert!(!work.root().join("link").exists());
    assert!(outside.join("rules").exists());
}

#[test]
fn test_clean_preserves_conflicted_files() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("file", "base\n");
    work.run_jj(["new", "-m", "left"]).success();
    work.write_file("file", "left side\n");
    work.run_jj(["new", "@-", "-m", "right"]).success();
    work.write_file("file", "right side\n");
    work.run_jj(["new", "description(substring:left) | @"])
        .success();
    let conflict = fs::read(work.root().join("file")).unwrap();
    assert!(
        String::from_utf8_lossy(&conflict).contains("<<<<<<<"),
        "{}",
        String::from_utf8_lossy(&conflict)
    );
    work.write_file(".gitignore", "file\n*.tmp\n");
    work.write_file("file.tmp", "remove");
    let before = metadata_files(&work.root().join(".kk"));
    work.run_jj(["clean"]).success();
    assert_eq!(fs::read(work.root().join("file")).unwrap(), conflict);
    assert!(!work.root().join("file.tmp").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
}

#[test]
fn test_clean_preserves_loaded_and_unloaded_submodules() {
    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"original",
        "source",
        &[],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["submodule", "add", source.path().to_str().unwrap(), "child"])
        .success();
    work.write_file(".gitignore", "child/\n*.tmp\n");
    work.write_file("child/local.tmp", "child work");
    work.write_file("remove.tmp", "remove");
    let before = metadata_files(&work.root().join(".kk"));
    work.run_jj(["clean"]).success();
    assert!(work.root().join("child/local.tmp").exists());
    assert!(!work.root().join("remove.tmp").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
    work.run_jj(["submodule", "unload", "child"]).success();
    work.write_file("child/local.tmp", "unloaded path");
    let before = metadata_files(&work.root().join(".kk"));
    work.run_jj(["clean", "child"]).success();
    assert!(work.root().join("child/local.tmp").exists());
    assert_eq!(metadata_files(&work.root().join(".kk")), before);
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "APFS rejects non-UTF-8 filenames before clean runs"
)]
fn test_clean_scan_failure_does_not_delete_earlier_candidates() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitignore", "*.tmp\n");
    work.write_file("a.tmp", "keep on failure");
    work.write_file(OsStr::from_bytes(b"\xff.tmp"), "unrepresentable path");
    let output = work.run_jj(["clean"]);
    assert!(!output.status.success());
    assert!(output.stdout.raw().is_empty());
    assert!(output.stderr.raw().contains("Non-UTF-8"));
    assert!(work.root().join("a.tmp").exists());
}
