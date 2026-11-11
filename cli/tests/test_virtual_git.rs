// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Instant;

use crate::common::TestEnvironment;

#[path = "../src/commands/virtual_git/progress.rs"]
mod subprocess_progress;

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

// Inspect the real Git subprocess and server pack filter, not just exported objects.
fn assert_transport_filter(trace: &Path, filter: Option<&str>) -> usize {
    let events: Vec<serde_json::Value> = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let arguments: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "start")
        .filter_map(|event| event["argv"].as_array())
        .collect();
    let fetches: Vec<_> = arguments
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "fetch"))
        .collect();
    assert!(!fetches.is_empty());
    for args in &fetches {
        let filters: Vec<_> = args
            .iter()
            .filter_map(|arg| arg.as_str())
            .filter(|arg| arg.starts_with("--filter="))
            .collect();
        assert_eq!(
            filters,
            filter
                .map(|value| format!("--filter={value}"))
                .into_iter()
                .collect::<Vec<_>>()
        );
    }
    if let Some(filter) = filter {
        let expected = format!("--filter={filter}");
        assert!(
            arguments
                .iter()
                .any(|args| args.iter().any(|arg| arg == "pack-objects")
                    && args.iter().any(|arg| arg.as_str() == Some(&expected)))
        );
    }
    fetches.len()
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

#[test_case::test_case(false; "owner")]
#[test_case::test_case(true; "nested owner")]
fn test_virtual_git_submodules_skip_unloaded(nested: bool) {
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
    let generator = env.work_dir("parent");
    generator
        .run_jj([
            "remote",
            "add",
            "upstream",
            source.git_dir().to_str().unwrap(),
        ])
        .success();
    let parent = if nested {
        generator.run_jj(["init", "owner"]).success();
        let owner = env.work_dir("parent/owner");
        owner
            .run_jj([
                "remote",
                "add",
                "upstream",
                source.git_dir().to_str().unwrap(),
            ])
            .success();
        owner
    } else {
        env.work_dir("parent")
    };
    parent
        .run_jj([
            "submodule",
            "add",
            source.git_dir().to_str().unwrap(),
            "child",
        ])
        .success();
    generator
        .run_jj([
            "virtual-git",
            "generate",
            "--recursive",
            "--blobs",
            "--unshallow",
            "--from-remote",
        ])
        .success();
    assert!(parent.root().join("child/.git/kk-virtual.toml").exists());
    assert!(!parent.root().join("child/.kk").exists());
    assert_eq!(
        git(&parent.root().join("child"), &["rev-parse", "HEAD"]),
        git(
            source.root(),
            &[
                "--git-dir",
                source.git_dir().to_str().unwrap(),
                "rev-parse",
                "HEAD"
            ]
        )
    );
    parent.run_jj(["submodule", "list"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert!(parent.root().join("child/.git/kk-virtual.toml").exists());
    generator.run_jj(["virtual-git", "clean"]).success();
    assert!(!parent.root().join("child/.git").exists());
    assert!(!parent.root().join("child/.kk").exists());
    generator
        .run_jj(["virtual-git", "generate", "--recursive"])
        .success();
    assert!(parent.root().join("child/.git/kk-virtual.toml").exists());
    parent.run_jj(["migrate"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let output = generator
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
    parent.run_jj(["submodule", "load", "child"]).success();
    generator
        .run_jj(["virtual-git", "generate", "--recursive"])
        .success();
    assert!(parent.root().join("child/.git/kk-virtual.toml").exists());
    parent.run_jj(["submodule", "remove", "child"]).success();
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

#[test_case::test_case("sha1")]
#[test_case::test_case("sha256")]
fn test_virtual_git_from_remote(object_hash: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", object_hash, "source"])
        .success();
    let source = env.work_dir("source");
    for name in ["one", "two", "three", "four"] {
        source.write_file("file", name);
        source.run_jj(["commit", "-m", name]).success();
    }
    source
        .run_jj(["bookmark", "create", "main", "-r", "@-"])
        .success();
    source
        .run_jj(["bookmark", "create", "previous", "-r", "@--"])
        .success();
    source.export_git_refs();
    let trace = env.home_dir().join("git-network-trace.jsonl");
    assert!(
        Command::new("git")
            .args(["config", "--file"])
            .arg(env.home_dir().join(".gitconfig"))
            .arg("trace2.eventTarget")
            .arg(&trace)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("--git-dir")
            .arg(source.git_dir())
            .args(["config", "uploadpack.allowFilter", "true"])
            .status()
            .unwrap()
            .success()
    );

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
            "--object-hash",
            object_hash,
            "--depth",
            "1",
            source.git_dir().to_str().unwrap(),
            "repo",
        ],
    )
    .success();
    let root = env.work_dir("repo");
    // Advancing the real remote must not import its new refs or commit tip.
    source.write_file("file", "remote-only");
    source.run_jj(["commit", "-m", "remote-only"]).success();
    source
        .run_jj(["bookmark", "set", "main", "-r", "@-"])
        .success();
    source.export_git_refs();
    root.write_file("local", "unpublished");
    root.run_jj(["commit", "-m", "local"]).success();
    let before = root
        .run_jj([
            "log",
            "--no-graph",
            "-r",
            "all()",
            "-T",
            "commit_id ++ '\n'",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    for (pass, (args, count)) in [(vec!["--depth", "3"], "5"), (vec!["--unshallow"], "5")]
        .into_iter()
        .enumerate()
    {
        let mut command = vec!["virtual-git", "generate", "--from-remote"];
        command.extend(args);
        let output = root.run_jj(command).success();
        assert_eq!(output.stdout.raw(), "");
        if pass == 0 {
            for message in [
                "total objects unknown",
                "Planned remote fetch:",
                "Fetch #1: starting",
                "Fetch #1: finished",
                "Remote cache:",
                "packed object entries",
            ] {
                assert!(
                    output.stderr.raw().contains(message),
                    "Missing progress {message}: {}",
                    output.stderr.raw()
                );
            }
        }
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            count
        );
        let types = git(
            root.root(),
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objecttype)",
            ],
        );
        assert!(types.lines().all(|kind| kind == "commit"));
    }
    assert_eq!(assert_transport_filter(&trace, Some("tree:0")), 1);
    fs::write(&trace, "").unwrap();
    root.run_jj([
        "virtual-git",
        "generate",
        "--from-remote",
        "origin",
        "--trees",
    ])
    .success();
    assert!(git(root.root(), &["ls-tree", "HEAD~4"]).contains("file"));
    assert_transport_filter(&trace, Some("blob:none"));
    fs::write(&trace, "").unwrap();
    root.run_jj([
        "virtual-git",
        "generate",
        "--from-remote",
        "origin",
        "--blobs",
    ])
    .success();
    assert_transport_filter(&trace, None);
    assert_eq!(git(root.root(), &["show", "HEAD~4:file"]).trim(), "one");
    assert_eq!(
        root.run_jj([
            "log",
            "--no-graph",
            "-r",
            "all()",
            "-T",
            "commit_id ++ '\n'"
        ])
        .success()
        .stdout
        .raw(),
        before
    );
    let head = fs::read(root.root().join(".git/HEAD")).unwrap();
    assert!(
        !root
            .run_jj(["virtual-git", "generate", "--from-remote", "missing"])
            .status
            .success()
    );
    assert_eq!(fs::read(root.root().join(".git/HEAD")).unwrap(), head);
    root.run_jj([
        "remote",
        "set-url",
        "origin",
        "/nonexistent/virtual-git-remote",
    ])
    .success();
    root.run_jj(["virtual-git", "generate"]).success();
    assert_eq!(git(root.root(), &["show", "HEAD~4:file"]).trim(), "one");
    let parameters = fs::read_to_string(root.root().join(".git/kk-virtual.toml")).unwrap();
    assert!(!parameters.contains("from_remote"));
    root.run_jj(["virtual-git", "clean"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    let previous = fs::read(root.root().join(".git/HEAD")).unwrap();
    assert!(
        !root
            .run_jj([
                "virtual-git",
                "generate",
                "--from-remote",
                "origin",
                "--unshallow"
            ])
            .status
            .success()
    );
    assert_eq!(fs::read(root.root().join(".git/HEAD")).unwrap(), previous);
    root.run_jj(["remote", "rename", "origin", "upstream"])
        .success();
    root.run_jj([
        "remote",
        "set-url",
        "upstream",
        source.git_dir().to_str().unwrap(),
    ])
    .success();
    root.run_jj(["virtual-git", "generate", "--unshallow", "--from-remote"])
        .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
        "5"
    );
    root.run_jj(["remote", "add", "origin", "/nonexistent/virtual-git-remote"])
        .success();
    for setting in [
        "git.fetch='upstream'",
        "git.fetch=['origin', 'upstream']",
        "git.fetch='glob:up*'",
    ] {
        root.run_jj(["virtual-git", "clean"]).success();
        let output = root
            .run_jj([
                "--quiet",
                "--config",
                setting,
                "virtual-git",
                "generate",
                "--unshallow",
                "--from-remote",
            ])
            .success();
        assert_eq!(output.stdout.raw(), "");
        assert_eq!(output.stderr.raw(), "");
        assert_eq!(
            git(root.root(), &["rev-list", "--count", "HEAD"]).trim(),
            "5"
        );
    }
    root.run_jj(["virtual-git", "clean"]).success();
    root.run_jj(["virtual-git", "generate"]).success();
    assert!(
        !root
            .run_jj(["virtual-git", "generate", "--unshallow", "--from-remote"])
            .status
            .success()
    );
}

#[test]
fn test_virtual_git_from_remote_recursive() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "root"]).success();
    let root = env.work_dir("root");
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    for message in ["one", "two"] {
        source.write_file("file", message);
        source.run_jj(["commit", "-m", message]).success();
    }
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
    root.run_jj([
        "remote",
        "add",
        "origin",
        source.git_dir().to_str().unwrap(),
    ])
    .success();
    root.run_jj([
        "clone",
        "--depth",
        "1",
        source.git_dir().to_str().unwrap(),
        "child",
    ])
    .success();
    root.run_jj(["init", "missing"]).success();
    assert!(
        !root
            .run_jj([
                "virtual-git",
                "generate",
                "--recursive",
                "--from-remote",
                "--unshallow",
                "--blobs"
            ])
            .status
            .success()
    );
    assert_eq!(
        git(&root.root().join("child"), &["rev-list", "--count", "HEAD"]).trim(),
        "2"
    );
    assert!(!root.root().join("missing/.git").exists());
}

// Hidden parents give each branch a genuinely missing frontier while all branches
// share one ancestor. No extra application command or test executable is needed.
fn batch_source(env: &TestEnvironment, name: &str, hash: &str, branches: usize) -> PathBuf {
    let source = env.work_dir(name).root().to_owned();
    fs::create_dir(&source).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .args(["--bare", "--quiet", "--template="])
            .arg(format!("--object-format={hash}"))
            .arg(&source)
            .status()
            .unwrap()
            .success()
    );
    let content = format!("{name} contents");
    let mut data = format!(
        "blob\nmark :1\ndata {}\n{content}\ncommit refs/heads/base\nmark :2\ncommitter Test \
         <test@example.com> 1700000000 +0000\ndata 4\nbase\nM 100644 :1 file\n\n",
        content.len()
    );
    for index in 0..branches {
        let parent = index * 2 + 3;
        let tip = parent + 1;
        for (mark, from, message) in [
            (parent, 2, format!("parent-{index}")),
            (tip, parent, format!("tip-{index}")),
        ] {
            data.push_str(&format!(
                "commit refs/heads/b{index:04}\nmark :{mark}\ncommitter Test <test@example.com> \
                 1700000000 +0000\ndata {}\n{message}\nfrom :{from}\n\n",
                message.len()
            ));
        }
    }
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(&source)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(data.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for args in [
        ["update-ref", "-d", "refs/heads/base"],
        ["symbolic-ref", "HEAD", "refs/heads/b0000"],
        ["config", "uploadpack.allowFilter", "true"],
    ] {
        assert!(
            Command::new("git")
                .arg("--git-dir")
                .arg(&source)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    source
}

fn batch_binary_id(binary: &std::ffi::OsStr) -> String {
    let output = Command::new("git")
        .args(["hash-object", "--no-filters"])
        .arg(binary)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn fetch_count(trace: &Path) -> usize {
    fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| {
            event["event"] == "start"
                && event["argv"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg == "fetch"))
        })
        .count()
}

#[test_case::test_case("sha1", 1)]
#[test_case::test_case("sha1", 2)]
#[test_case::test_case("sha1", 0)]
#[test_case::test_case("sha256", 0)]
fn test_virtual_git_batches_missing_frontiers(hash: &str, depth: u32) {
    let env = TestEnvironment::default();
    let source = batch_source(&env, "batch-source", hash, 32);
    env.run_jj_in(
        ".",
        [
            "clone",
            "--object-hash",
            hash,
            "--depth",
            "1",
            source.to_str().unwrap(),
            "repo",
        ],
    )
    .success();
    let root = env.work_dir("repo");
    root.write_file("local", "unpublished");
    root.run_jj(["commit", "-m", "unpublished"]).success();
    let shallow_before = fs::read(root.git_dir().join("shallow")).unwrap();
    let trace = env.home_dir().join("batch-trace.jsonl");
    assert!(
        Command::new("git")
            .args(["config", "--file"])
            .arg(env.home_dir().join(".gitconfig"))
            .arg("trace2.eventTarget")
            .arg(&trace)
            .status()
            .unwrap()
            .success()
    );
    let depth_value = depth.to_string();
    let mut args = vec!["virtual-git", "generate", "--from-remote"];
    if depth == 0 {
        args.push("--unshallow");
    } else {
        args.extend(["--depth", &depth_value]);
    }
    let graph = || {
        let mut ids = git(root.root(), &["rev-list", "--all", "HEAD"])
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    let mut before = None;
    let mut old_graph = None;
    let report_path = std::env::var_os("KK_VIRTUAL_GIT_BATCH_REPORT_DIR").map(PathBuf::from);
    let case = format!("shared-base-32-{hash}-depth-{depth}");
    if let Some(binary) = std::env::var_os("KK_VIRTUAL_GIT_BATCH_BASELINE") {
        let environment = env.new_jj_cmd();
        let mut command = Command::new(&binary);
        command.env_clear().current_dir(root.root());
        for (key, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            }
        }
        fs::write(&trace, "").unwrap();
        let started = Instant::now();
        let output = command.args(&args).output().unwrap();
        let elapsed = started.elapsed().as_millis();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let count = fetch_count(&trace);
        assert_eq!(count, if depth == 1 { 0 } else { 32 });
        old_graph = Some(graph());
        let version = Command::new(&binary).arg("--version").output().unwrap();
        before = Some(
            serde_json::json!({"version": String::from_utf8(version.stdout).unwrap().trim(), "fetch_calls": count, "elapsed_ms": elapsed, "binary_git_blob_id": batch_binary_id(&binary)}),
        );
        if let Some(path) = &report_path {
            fs::copy(
                &trace,
                path.join(format!("virtual-git-batch-{case}-before.jsonl")),
            )
            .unwrap();
        }
        root.run_jj(["virtual-git", "clean"]).success();
    }
    fs::write(&trace, "").unwrap();
    let started = Instant::now();
    let output = root.run_jj(args).success();
    let elapsed = started.elapsed().as_millis();
    assert_eq!(output.stdout.raw(), "");
    assert!(output.stderr.raw().contains("Planned remote fetch:"));
    assert_eq!(fetch_count(&trace), usize::from(depth != 1));
    let ids = graph();
    assert_eq!(
        ids.len(),
        match depth {
            1 => 33,
            2 => 65,
            _ => 66,
        }
    );
    if let Some(old) = old_graph {
        assert_eq!(ids, old);
    }
    assert_eq!(
        fs::read(root.git_dir().join("shallow")).unwrap(),
        shallow_before
    );
    assert!(!git(root.root(), &["for-each-ref"]).contains("kk-virtual-fetch"));
    let report = serde_json::json!({"case": case, "before": before, "after": {"fetch_calls": fetch_count(&trace), "elapsed_ms": elapsed, "commits": ids.len(), "commit_ids": &ids, "binary_git_blob_id": batch_binary_id(env.new_jj_cmd().get_program()), "source_revision": std::env::var("KK_VIRTUAL_GIT_BATCH_SOURCE").ok()}, "flags": {"depth": (depth != 0).then_some(depth), "unshallow": depth == 0, "trees": false, "blobs": false}, "timing_note": "Single local control sample; baseline ran first. Not an end-to-end remote speedup measurement."});
    println!("Batch control: {report}");
    if let Some(path) = report_path {
        fs::copy(
            &trace,
            path.join(format!("virtual-git-batch-{case}-after.jsonl")),
        )
        .unwrap();
        fs::write(
            path.join(format!("virtual-git-batch-{case}.json")),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn test_virtual_git_batch_can_split_between_default_remotes() {
    let env = TestEnvironment::default();
    let first = batch_source(&env, "first", "sha1", 1);
    let second = batch_source(&env, "second", "sha1", 1);
    env.run_jj_in(
        ".",
        ["clone", "--depth", "1", first.to_str().unwrap(), "repo"],
    )
    .success();
    let root = env.work_dir("repo");
    root.run_jj(["remote", "add", "second", second.to_str().unwrap()])
        .success();
    root.run_jj([
        "fetch", "--remote", "second", "--branch", "b0000", "--depth", "1",
    ])
    .success();
    root.run_jj([
        "--config",
        "git.fetch=['origin', 'second']",
        "virtual-git",
        "generate",
        "--unshallow",
        "--from-remote",
    ])
    .success();
    assert_eq!(
        git(root.root(), &["rev-list", "--all", "HEAD", "--count"]).trim(),
        "6"
    );
}
