// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::common::TestEnvironment;

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn test_virtual_git_generate_refresh_and_clean() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let repo = env.work_dir("repo");
    repo.write_file("file", "original\n");
    repo.run_jj(["commit", "-m", "baseline"]).success();
    repo.write_file("file", "changed\n");
    let output = repo
        .run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert_eq!(output.stdout.raw(), "");
    assert!(
        output
            .stderr
            .raw()
            .contains("Generating virtual Git metadata for")
    );
    assert!(output.stderr.raw().contains("Export complete:"));
    assert!(output.stderr.raw().contains("1 succeeded, 0 failed"));
    let quiet = repo
        .run_jj([
            "--quiet",
            "virtual-git",
            "generate",
            "--blobs",
            "--unshallow",
        ])
        .success();
    assert_eq!(quiet.stdout.raw(), "");
    assert_eq!(quiet.stderr.raw(), "");
    assert!(!repo.root().join(".kk/virtual-git-owner").exists());
    let head = git(repo.root(), &["rev-parse", "HEAD"]);
    assert!(git(repo.root(), &["log", "-1", "--format=%s"]).contains("baseline"));
    assert_eq!(git(repo.root(), &["status", "--porcelain"]), " M file\n");
    assert!(!repo.root().join(".git/objects/info/alternates").exists());
    repo.run_jj(["status"]).success();
    repo.run_jj(["commit", "-m", "next"]).success();
    repo.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert_ne!(git(repo.root(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(repo.root(), &["status", "--porcelain"]), "");
    // Git-only state is discarded on regeneration and never imported into kk.
    git(repo.root(), &["update-ref", "refs/heads/git-only", "HEAD"]);
    assert!(
        !repo
            .run_jj(["bookmark", "list"])
            .success()
            .stdout
            .raw()
            .contains("git-only")
    );
    repo.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert!(!git(repo.root(), &["for-each-ref"]).contains("git-only"));
    repo.run_jj(["virtual-git", "clean"]).success();
    repo.run_jj(["virtual-git", "clean"]).success();
    assert!(!repo.root().join(".git").exists());
}

#[test]
fn test_virtual_git_recursive_and_unborn() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    env.run_jj_in("repo", ["init", "nested"]).success();
    let root = env.work_dir("repo");
    let child = env.work_dir("repo/nested");
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert!(!child.root().join(".git").exists());
    root.run_jj([
        "virtual-git",
        "generate",
        "--recursive",
        "--blobs",
        "--unshallow",
    ])
    .success();
    assert!(child.root().join(".git/kk-virtual.toml").exists());
    assert_eq!(git(child.root(), &["ls-files"]), "");
    child.write_file("new", "new");
    assert_eq!(git(child.root(), &["status", "--porcelain"]), "?? new\n");
    root.run_jj(["virtual-git", "clean"]).success();
    assert!(!root.root().join(".git").exists());
    assert!(!child.root().join(".git").exists());
}

#[test]
fn test_virtual_git_foreign_metadata_and_failed_refresh() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("file", "one");
    root.run_jj(["commit", "-m", "one"]).success();
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    let previous = fs::read(root.root().join(".git/HEAD")).unwrap();
    // A failed Git invocation cannot publish a partially prepared view.
    let output = root.run_jj([
        "--config",
        "git.executable-path='/nonexistent/git'",
        "virtual-git",
        "generate",
    ]);
    assert!(!output.status.success());
    assert_eq!(fs::read(root.root().join(".git/HEAD")).unwrap(), previous);
    root.run_jj(["status"]).success();
    fs::remove_file(root.root().join(".git/kk-virtual.toml")).unwrap();
    fs::create_dir(root.root().join(".git/kk-virtual.toml")).unwrap();
    assert!(!root.run_jj(["virtual-git", "clean"]).status.success());
    assert!(root.root().join(".git/HEAD").exists());
}

#[test]
fn test_virtual_git_refs_and_merge_rejection() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("file", "one");
    root.run_jj(["commit", "-m", "one"]).success();
    root.run_jj(["bookmark", "create", "main", "-r", "@-"])
        .success();
    root.run_jj(["tag", "set", "v1", "-r", "@-"]).success();
    root.run_jj(["remote", "add", "origin", "https://example.com/repo.git"])
        .success();
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-parse", "main"]),
        git(root.root(), &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(root.root(), &["rev-parse", "v1"]),
        git(root.root(), &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(root.root(), &["remote", "get-url", "origin"]).trim(),
        "https://example.com/repo.git"
    );
    let old = fs::read(root.root().join(".git/HEAD")).unwrap();
    root.run_jj(["new", "root()", "-m", "side"]).success();
    root.run_jj(["new", "main", "@", "-m", "merge"]).success();
    assert!(
        !root
            .run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
            .status
            .success()
    );
    assert_eq!(fs::read(root.root().join(".git/HEAD")).unwrap(), old);
}

#[test]
fn test_virtual_git_submodules_skip_unloaded() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "child");
    source.run_jj(["commit", "-m", "child"]).success();
    source
        .run_jj(["bookmark", "create", "main", "-r", "@-"])
        .success();
    source.export_git_refs();
    assert!(
        Command::new("git")
            .arg("--git-dir")
            .arg(source.git_dir())
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .status()
            .unwrap()
            .success()
    );
    env.run_jj_in(".", ["init", "parent"]).success();
    let parent = env.work_dir("parent");
    parent
        .run_jj([
            "submodule",
            "add",
            source.git_dir().to_str().unwrap(),
            "child",
        ])
        .success();
    parent
        .run_jj([
            "virtual-git",
            "generate",
            "--recursive",
            "--blobs",
            "--unshallow",
        ])
        .success();
    assert!(parent.root().join("child/.git/kk-virtual.toml").exists());
    parent.run_jj(["submodule", "list"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert!(parent.root().join("child/.git/kk-virtual.toml").exists());
    parent.run_jj(["migrate"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let output = parent
        .run_jj([
            "virtual-git",
            "generate",
            "--recursive",
            "--blobs",
            "--unshallow",
        ])
        .success();
    assert!(!output.stderr.to_string().contains("skip"));
    assert!(!parent.root().join("child/.git").exists());
}

#[test_case::test_case("sha1")]
#[test_case::test_case("sha256")]
fn test_virtual_git_status_and_recovery(object_hash: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", object_hash, "repo"])
        .success();
    let root = env.work_dir("repo");
    root.write_file("delete", "gone");
    root.write_file(".gitignore", "ignored\n");
    root.run_jj(["commit", "-m", "baseline"]).success();
    fs::remove_file(root.root().join("delete")).unwrap();
    root.write_file("added", "added");
    root.write_file("ignored", "ignored");
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    let status = git(root.root(), &["status", "--porcelain"]);
    assert!(status.contains(" D delete\n"), "{status}");
    assert!(status.contains("?? added\n"), "{status}");
    assert!(!status.contains("ignored"), "{status}");
    fs::rename(
        root.root().join(".git"),
        root.root().join(".kk/virtual-git.old"),
    )
    .unwrap();
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert!(root.root().join(".git/HEAD").exists());
    assert!(!root.root().join(".kk/virtual-git.old").exists());
    root.run_jj(["new", "-r", "root()"]).success();
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert!(git(root.root(), &["symbolic-ref", "HEAD"]).contains("kk-unborn"));
}

#[test]
fn test_virtual_git_conflict_preserves_previous_view() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("file", "base");
    root.run_jj(["commit", "-m", "base"]).success();
    root.run_jj(["bookmark", "create", "base", "-r", "@-"])
        .success();
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    let previous = fs::read(root.root().join(".git/HEAD")).unwrap();
    root.write_file("file", "left");
    root.run_jj(["bookmark", "create", "left"]).success();
    root.run_jj(["new", "base"]).success();
    root.write_file("file", "right");
    root.run_jj(["new", "left", "@"]).success();
    root.run_jj(["new"]).success();
    assert!(
        !root
            .run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
            .status
            .success()
    );
    assert_eq!(fs::read(root.root().join(".git/HEAD")).unwrap(), previous);
}

#[test]
fn test_virtual_git_recursive_failure_preserves_foreign_metadata() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    env.run_jj_in("repo", ["init", "foreign"]).success();
    env.run_jj_in("repo", ["init", "owned"]).success();
    let root = env.work_dir("repo");
    let foreign = root.root().join("foreign/.git");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("HEAD"), "ref: refs/heads/foreign\n").unwrap();
    assert!(
        !root
            .run_jj([
                "virtual-git",
                "generate",
                "--recursive",
                "--blobs",
                "--unshallow"
            ])
            .status
            .success()
    );
    assert!(root.root().join(".git/kk-virtual.toml").exists());
    assert!(root.root().join("owned/.git/kk-virtual.toml").exists());
    assert_eq!(
        fs::read_to_string(foreign.join("HEAD")).unwrap(),
        "ref: refs/heads/foreign\n"
    );
    assert!(!root.run_jj(["virtual-git", "clean"]).status.success());
    assert!(!root.root().join("owned/.git").exists());
    assert!(foreign.join("HEAD").exists());
}

#[test]
fn test_virtual_git_shallow_refresh() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "first");
    source.run_jj(["commit", "-m", "first"]).success();
    source.write_file("file", "second");
    source.run_jj(["commit", "-m", "second"]).success();
    source
        .run_jj(["bookmark", "create", "main", "-r", "@-"])
        .success();
    source.export_git_refs();
    assert!(
        Command::new("git")
            .arg("--git-dir")
            .arg(source.git_dir())
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .status()
            .unwrap()
            .success()
    );
    env.run_jj_in(
        ".",
        [
            "clone",
            "--depth",
            "1",
            source.git_dir().to_str().unwrap(),
            "repo",
        ],
    )
    .success();
    let root = env.work_dir("repo");
    for _ in 0..2 {
        root.run_jj(["virtual-git", "generate", "--blobs"])
            .success();
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
    }
    root.run_jj(["fetch", "--branch", "main", "--depth", "2"])
        .success();
    root.run_jj(["virtual-git", "generate", "--blobs"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "1"
    );
    root.run_jj(["virtual-git", "generate", "--blobs", "--unshallow"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "2"
    );
}

#[test]
fn test_virtual_git_full_source_stays_depth_one() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("file", "first");
    root.run_jj(["commit", "-m", "first"]).success();
    let first = root
        .run_jj(["log", "--no-graph", "-r", "@-", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    for message in ["second", "third"] {
        root.write_file("file", message);
        root.run_jj(["commit", "-m", message]).success();
    }
    for _ in 0..2 {
        root.run_jj(["virtual-git", "generate", "--blobs"])
            .success();
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            "1"
        );
        let objects = git(
            root.root(),
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objecttype)",
            ],
        );
        assert_eq!(objects.lines().filter(|kind| *kind == "commit").count(), 1);
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(root.root())
                .args(["cat-file", "-e", first.trim()])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    // Simulate an old full-history view, then verify regeneration removes its objects.
    let head = git(root.root(), &["rev-parse", "HEAD"]);
    git(
        root.root(),
        &[
            "fetch",
            "--unshallow",
            root.git_dir().to_str().unwrap(),
            head.trim(),
        ],
    );
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "3"
    );
    root.run_jj(["virtual-git", "clean"]).success();
    root.run_jj(["virtual-git", "generate", "--blobs"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "1"
    );
    let objects = git(
        root.root(),
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype)",
        ],
    );
    assert_eq!(objects.lines().filter(|kind| *kind == "commit").count(), 1);
}

#[test_case::test_case("sha1")]
#[test_case::test_case("sha256")]
fn test_virtual_git_default_history_and_identity(object_hash: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", object_hash, "repo"])
        .success();
    let root = env.work_dir("repo");
    for name in ["one", "two", "three"] {
        root.write_file("file", name);
        root.run_jj(["commit", "-m", name]).success();
    }
    for (shallow, count) in [(false, "3"), (true, "1"), (false, "3")] {
        let mut args = vec![
            "--config",
            "user.name='Export User'",
            "--config",
            "user.email='export@example.com'",
            "virtual-git",
            "generate",
        ];
        args.push("--blobs");
        if shallow {
            args.push("--depth");
            args.push("1");
        } else {
            args.push("--unshallow");
        }
        root.run_jj(["virtual-git", "clean"]).success();
        root.run_jj(args).success();
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            count
        );
        assert_eq!(
            git(root.root(), &["config", "--local", "user.name"]).trim(),
            "Export User"
        );
        assert_eq!(
            git(root.root(), &["config", "--local", "user.email"]).trim(),
            "export@example.com"
        );
    }
}

#[test]
fn test_virtual_git_recursive_modes_and_identity() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    env.run_jj_in("repo", ["init", "child"]).success();
    let parent = env.work_dir("repo");
    let child = env.work_dir("repo/child");
    for (root, name, email) in [
        (&parent, "Parent", "parent@example.com"),
        (&child, "Child", "child@example.com"),
    ] {
        root.run_jj(["config", "set", "--repo", "user.name", name])
            .success();
        root.run_jj(["config", "set", "--repo", "user.email", email])
            .success();
        for message in ["first", "second"] {
            root.write_file("file", message);
            root.run_jj(["commit", "-m", message]).success();
        }
    }
    for shallow in [true, false] {
        let mut args = vec!["virtual-git", "generate", "--recursive"];
        args.push("--blobs");
        if shallow {
            args.push("--depth");
            args.push("1");
        } else {
            args.push("--unshallow");
        }
        parent
            .run_jj_with(|command| {
                command
                    .args(args)
                    .env_remove("KK_USER")
                    .env_remove("KK_EMAIL")
            })
            .success();
        for (root, name, email) in [
            (&parent, "Parent", "parent@example.com"),
            (&child, "Child", "child@example.com"),
        ] {
            assert_eq!(
                git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
                if shallow { "1" } else { "2" }
            );
            assert_eq!(
                git(root.root(), &["config", "--local", "user.name"]).trim(),
                name
            );
            assert_eq!(
                git(root.root(), &["config", "--local", "user.email"]).trim(),
                email
            );
        }
    }
}

#[test_case::test_case("sha1")]
#[test_case::test_case("sha256")]
fn test_virtual_git_records_depth_and_objects(object_hash: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", object_hash, "repo"])
        .success();
    let root = env.work_dir("repo");
    for name in ["one", "two", "three"] {
        root.write_file("file", name);
        root.run_jj(["commit", "-m", name]).success();
    }
    for (extra, count) in [
        (vec![], "1"),
        (vec!["--depth", "2"], "2"),
        (vec!["--unshallow"], "3"),
    ] {
        let mut args = vec!["virtual-git", "generate"];
        args.extend(extra);
        root.run_jj(["virtual-git", "clean"]).success();
        root.run_jj(args).success();
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            count
        );
        let kinds = git(
            root.root(),
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objecttype)",
            ],
        );
        assert!(kinds.lines().all(|kind| kind == "commit"));
        assert!(!root.root().join(".git/index").exists());
        assert!(git(root.root(), &["log", "--format=%s"]).contains("three"));
    }
    root.run_jj(["virtual-git", "generate", "--blobs"])
        .success();
    assert_eq!(git(root.root(), &["status", "--porcelain"]), "");
    root.run_jj(["virtual-git", "clean"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    assert!(!root.root().join(".git/index").exists());
    let kinds = git(
        root.root(),
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype)",
        ],
    );
    assert!(kinds.lines().all(|kind| kind == "commit"));
    for extra in [
        vec!["--depth", "0"],
        vec!["--depth", "2", "--unshallow"],
        vec!["--shallow"],
    ] {
        let mut args = vec!["virtual-git", "generate"];
        args.extend(extra);
        assert!(!root.run_jj(args).status.success());
    }
}

#[test]
fn test_virtual_git_merge_depth() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("base", "base");
    root.run_jj(["commit", "-m", "base"]).success();
    let base = root
        .run_jj(["log", "--no-graph", "-r", "@-", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    root.write_file("left", "left");
    root.run_jj(["commit", "-m", "left"]).success();
    let left = root
        .run_jj(["log", "--no-graph", "-r", "@-", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    root.run_jj(["new", base.trim()]).success();
    root.write_file("right", "right");
    root.run_jj(["commit", "-m", "right"]).success();
    root.run_jj(["new", left.trim(), "@-", "-m", "merge"])
        .success();
    root.run_jj(["new"]).success();
    for (args, count) in [
        (vec!["virtual-git", "generate"], "1"),
        (vec!["virtual-git", "generate", "--depth", "2"], "3"),
        (vec!["virtual-git", "generate", "--unshallow"], "4"),
    ] {
        root.run_jj(["virtual-git", "clean"]).success();
        root.run_jj(args).success();
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            count
        );
    }
}

#[test]
fn test_virtual_git_trees_and_blobs() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("file", "contents");
    root.run_jj(["commit", "-m", "file"]).success();
    for flags in [
        vec!["--blobs"],
        vec!["--trees"],
        vec![],
        vec!["--trees", "--blobs"],
    ] {
        let has_blobs = flags.contains(&"--blobs");
        let has_trees = has_blobs || flags.contains(&"--trees");
        let mut args = vec!["virtual-git", "generate"];
        args.extend(flags);
        root.run_jj(["virtual-git", "clean"]).success();
        root.run_jj(args).success();
        let kinds = git(
            root.root(),
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objecttype)",
            ],
        );
        assert_eq!(kinds.lines().any(|kind| kind == "blob"), has_blobs);
        assert_eq!(kinds.lines().any(|kind| kind == "tree"), has_trees);
        assert_eq!(root.root().join(".git/index").exists(), has_blobs);
        if has_trees {
            assert!(git(root.root(), &["ls-tree", "HEAD"]).contains("file"));
        }
        if has_blobs {
            assert_eq!(git(root.root(), &["status", "--porcelain"]), "");
        }
    }
    assert!(
        !root
            .run_jj(["virtual-git", "generate", "--objects"])
            .status
            .success()
    );
}

#[test]
fn test_virtual_git_persistent_incremental_parameters() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    for message in ["one", "two", "three"] {
        root.write_file("file", message);
        root.run_jj(["commit", "-m", message]).success();
    }
    root.run_jj(["virtual-git", "generate", "--unshallow", "--blobs"])
        .success();
    let before = git(root.root(), &["rev-parse", "HEAD"]);
    root.run_jj(["virtual-git", "generate"]).success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "3"
    );
    root.run_jj(["virtual-git", "generate", "--depth", "1"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "3"
    );
    assert!(root.root().join(".git/index").exists());
    root.write_file("file", "four");
    root.run_jj(["commit", "-m", "four"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "4"
    );
    let parameters: toml::Value =
        toml::from_str(&fs::read_to_string(root.root().join(".git/kk-virtual.toml")).unwrap())
            .unwrap();
    assert_eq!(parameters["unshallow"].as_bool(), Some(true));
    assert_eq!(parameters["blobs"].as_bool(), Some(true));
    assert!(parameters.get("depth").is_none());
    root.run_jj(["new", "root()"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    git(root.root(), &["cat-file", "-e", before.trim()]);
    root.run_jj(["virtual-git", "clean"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    let parameters: toml::Value =
        toml::from_str(&fs::read_to_string(root.root().join(".git/kk-virtual.toml")).unwrap())
            .unwrap();
    assert_eq!(parameters["depth"].as_integer(), Some(1));
    assert_eq!(parameters["blobs"].as_bool(), Some(false));
}

#[test]
fn test_virtual_git_appends_shallow_history_and_keeps_packs() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let root = env.work_dir("repo");
    root.write_file("file", "one");
    root.run_jj(["commit", "-m", "one"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    for message in ["two", "three"] {
        root.write_file("file", message);
        root.run_jj(["commit", "-m", message]).success();
        root.run_jj(["virtual-git", "generate"]).success();
    }
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "3"
    );
    root.run_jj(["virtual-git", "generate", "--blobs"])
        .success();
    git(root.root(), &["repack", "-ad"]);
    root.run_jj(["virtual-git", "generate", "--trees"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "3"
    );
    assert!(git(root.root(), &["ls-tree", "HEAD"]).contains("file"));
    let old = fs::read(root.root().join(".git/HEAD")).unwrap();
    fs::write(root.root().join(".git/kk-virtual.toml"), "depth = 0").unwrap();
    assert!(!root.run_jj(["virtual-git", "generate"]).status.success());
    assert_eq!(fs::read(root.root().join(".git/HEAD")).unwrap(), old);
    root.run_jj(["virtual-git", "clean"]).success();
}

#[test]
fn test_virtual_git_remembers_recursive_and_individual_capabilities() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    env.run_jj_in("repo", ["init", "child"]).success();
    let parent = env.work_dir("repo");
    let child = env.work_dir("repo/child");
    for root in [&parent, &child] {
        for value in ["one", "two", "three"] {
            root.write_file("file", value);
            root.run_jj(["commit", "-m", value]).success();
        }
    }
    child
        .run_jj(["virtual-git", "generate", "--unshallow", "--blobs"])
        .success();
    parent
        .run_jj([
            "virtual-git",
            "generate",
            "--depth",
            "3",
            "--trees",
            "--recursive",
        ])
        .success();
    parent
        .run_jj(["virtual-git", "generate", "--depth", "1"])
        .success();
    assert_eq!(
        git(parent.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "3"
    );
    child.write_file("file", "four");
    child.run_jj(["commit", "-m", "four"]).success();
    parent.run_jj(["virtual-git", "generate"]).success();
    assert_eq!(
        git(child.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "4"
    );
    assert!(child.root().join(".git/index").exists());
    let parameters: toml::Value =
        toml::from_str(&fs::read_to_string(parent.root().join(".git/kk-virtual.toml")).unwrap())
            .unwrap();
    assert_eq!(parameters["recursive"].as_bool(), Some(true));
    assert_eq!(parameters["depth"].as_integer(), Some(3));
    parent.run_jj(["virtual-git", "clean"]).success();
    fs::create_dir(parent.root().join(".git")).unwrap();
    fs::write(parent.root().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(parent.root().join(".git/kk-virtual"), "").unwrap();
    parent.run_jj(["status"]).success();
    // The obsolete marker is foreign metadata, not a view we may replace or clean.
    for action in ["generate", "clean"] {
        let output = parent.run_jj(["virtual-git", action]);
        assert!(!output.status.success());
        assert!(output.stderr.raw().contains("foreign Git metadata"));
        assert!(parent.root().join(".git/kk-virtual").exists());
    }
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn test_virtual_git_rejects_explicit_sync(blobs: bool) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let repo = env.work_dir("repo");
    repo.write_file("file", "content");
    repo.run_jj(["commit", "-m", "baseline"]).success();
    if blobs {
        repo.run_jj(["virtual-git", "generate", "--blobs"])
            .success();
    } else {
        repo.run_jj(["virtual-git", "generate"]).success();
    }

    let head = fs::read(repo.root().join(".git/HEAD")).unwrap();
    let marker = fs::read(repo.root().join(".git/kk-virtual.toml")).unwrap();
    for command in ["sync-to-git", "sync-from-git"] {
        let output = repo.run_jj([command, "--tags"]);
        assert!(!output.status.success());
        assert!(output.stderr.raw().contains("kk virtual-git clean"));
        assert_eq!(fs::read(repo.root().join(".git/HEAD")).unwrap(), head);
        assert_eq!(
            fs::read(repo.root().join(".git/kk-virtual.toml")).unwrap(),
            marker
        );
    }

    repo.run_jj(["virtual-git", "clean"]).success();
    repo.run_jj(["sync-to-git", "@-"]).success();
    let output = repo.run_jj(["virtual-git", "generate"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("foreign Git metadata"));
    assert!(repo.root().join(".git").is_dir());
    assert!(!repo.root().join(".git/kk-virtual.toml").exists());
}
