// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::path::Path;
use std::process::Command;

use test_case::test_case;

use crate::common::LiveCommand;
use crate::common::TestEnvironment;

fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

#[test]
fn git_import_requires_selection() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let output = env.run_jj_in("repo", ["sync-from-git"]);
    assert!(
        output
            .to_string()
            .contains("Select commits or reference types")
    );
}

#[test]
fn round_trip_references_without_checkout() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init", "--initial-branch=main"]);
    dir.write_file("file", "content");
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["bookmark", "create", "main", "-r", "@-"])
        .success();
    let before_head = std::fs::read(dir.root().join(".git/HEAD")).unwrap();
    dir.run_jj(["sync-to-git", "--bookmarks"]).success();
    let first = git(dir.root(), &["rev-parse", "main"]);
    assert_eq!(git(dir.root(), &["show", "main:file"]), "content");
    assert!(!dir.root().join(".git/index").exists());
    assert_eq!(
        std::fs::read(dir.root().join(".git/HEAD")).unwrap(),
        before_head
    );
    git(
        dir.root(),
        &[
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.com",
            "tag",
            "-a",
            "release",
            "-m",
            "annotation",
            "main",
        ],
    );
    let before_wc = dir
        .run_jj(["log", "-r", "@", "--no-graph", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    dir.run_jj(["sync-from-git", "--tags"]).success();
    let after_wc = dir
        .run_jj(["log", "-r", "@", "--no-graph", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    assert_eq!(before_wc, after_wc);
    git(dir.root(), &["tag", "--delete", "release"]);
    dir.run_jj(["sync-to-git", "--tags"]).success();
    assert_eq!(git(dir.root(), &["cat-file", "-t", "release"]), "commit");
    assert_eq!(git(dir.root(), &["rev-parse", "release^{commit}"]), first);
    dir.run_jj(["bookmark", "delete", "main"]).success();
    dir.run_jj(["sync-to-git", "--bookmarks", "--delete-bookmarks"])
        .success();
    assert_eq!(
        std::fs::read(dir.root().join(".git/HEAD")).unwrap(),
        before_head
    );
    assert!(git(dir.root(), &["for-each-ref", "refs/heads/"]).is_empty());
}

#[test_case("sha1")]
#[test_case("sha256")]
fn exact_selection_remains_shallow_and_can_deepen(format: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", format, "repo"])
        .success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init", &format!("--object-format={format}")]);
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["commit", "-m", "second"]).success();
    dir.run_jj(["sync-to-git", "@-"]).success();
    assert!(
        !std::fs::read_to_string(dir.root().join(".git/shallow"))
            .unwrap()
            .is_empty()
    );
    dir.run_jj(["sync-to-git", "::@-"]).success();
    assert!(!dir.root().join(".git/shallow").exists());
    assert_eq!(
        git(dir.root(), &["rev-parse", "--is-shallow-repository"]).trim(),
        "false"
    );
    assert!(git(dir.root(), &["for-each-ref"]).is_empty());
}

#[test_case("sha1")]
#[test_case("sha256")]
fn export_preserves_unselected_shallow_entries(format: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", format, "repo"])
        .success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init", &format!("--object-format={format}")]);
    dir.write_file("file", "first");
    dir.run_jj(["commit", "-m", "first"]).success();
    let first = dir
        .run_jj(["log", "-r", "@-", "--no-graph", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    dir.write_file("file", "second");
    dir.run_jj(["commit", "-m", "second"]).success();
    let second = dir
        .run_jj(["log", "-r", "@-", "--no-graph", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    dir.write_file("file", "third");
    dir.run_jj(["commit", "-m", "third"]).success();
    dir.run_jj(["sync-to-git", "@-"]).success();
    let third = std::fs::read_to_string(dir.root().join(".git/shallow")).unwrap();

    // The first commit exists only in kk. The unrelated third commit exists in Git
    // and will have its parent after this export, but its boundary must stay put.
    let unknown = "1".repeat(first.len());
    let shallow_path = dir.root().join(".git/shallow");
    let old_entries = format!("{first}\n{unknown}\n{third}");
    std::fs::write(&shallow_path, &old_entries).unwrap();
    for _ in 0..2 {
        dir.run_jj(["sync-to-git", "@--"]).success();
        let entries = std::fs::read_to_string(&shallow_path).unwrap();
        for entry in old_entries.lines() {
            assert!(entries.lines().any(|line| line == entry));
        }

        let missing = Command::new("git")
            .arg("-C")
            .arg(dir.root())
            .args(["cat-file", "-e", &first])
            .output()
            .unwrap();
        assert!(!missing.status.success());
        assert_eq!(
            git(dir.root(), &["show", &format!("{second}:file")]),
            "second"
        );
    }
}

#[test]
fn branch_rewrite_requires_force_and_tag_selection_is_independent() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["bookmark", "create", "feature", "-r", "@-"])
        .success();
    dir.run_jj(["sync-to-git", "--bookmarks"]).success();
    let old = git(dir.root(), &["rev-parse", "feature"]);
    dir.run_jj(["describe", "-r", "feature", "-m", "rewritten"])
        .success();
    let output = dir.run_jj(["sync-to-git", "--bookmarks"]);
    assert!(!output.status.success());
    assert_eq!(git(dir.root(), &["rev-parse", "feature"]), old);
    dir.run_jj(["sync-to-git", "--bookmarks", "--force-bookmarks"])
        .success();
    assert_ne!(git(dir.root(), &["rev-parse", "feature"]), old);
    git(dir.root(), &["tag", "git-only", "feature"]);
    dir.run_jj(["sync-to-git", "--bookmarks", "--delete"])
        .success();
    assert_eq!(git(dir.root(), &["tag", "--list"]), "git-only");
    dir.run_jj(["sync-to-git", "--tags", "--delete-tags"])
        .success();
    assert!(git(dir.root(), &["tag", "--list"]).is_empty());
}

#[test]
fn import_git_range_does_not_change_working_files() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init", "--initial-branch=main"]);
    dir.write_file("file", "first");
    git(dir.root(), &["add", "file"]);
    git(
        dir.root(),
        &[
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "first",
        ],
    );
    dir.write_file("file", "second");
    git(dir.root(), &["add", "file"]);
    git(
        dir.root(),
        &[
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "second",
        ],
    );
    let index = std::fs::read(dir.root().join(".git/index")).unwrap();
    let head = std::fs::read(dir.root().join(".git/HEAD")).unwrap();
    dir.run_jj(["sync-from-git", "main~1..main"]).success();
    assert_eq!(std::fs::read(dir.root().join(".git/index")).unwrap(), index);
    assert_eq!(std::fs::read(dir.root().join(".git/HEAD")).unwrap(), head);
    assert_eq!(
        std::fs::read_to_string(dir.root().join("file")).unwrap(),
        "second"
    );
    dir.run_jj(["sync-from-git", "--branches"]).success();
    let output = dir
        .run_jj(["log", "-r", "main", "--no-graph", "-T", "description"])
        .success();
    assert!(output.stdout.raw().contains("second"));
}

#[test]
fn index_conflicts_reject_both_directions() {
    use std::io::Write as _;
    use std::process::Stdio;

    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.write_file("file", "content");
    let blob = git(dir.root(), &["hash-object", "-w", "file"]);
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir.root())
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("100644 {blob} 1\tfile\n100644 {blob} 2\tfile\n").as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    let before = std::fs::read(dir.root().join(".git/index")).unwrap();
    for args in [
        ["sync-to-git", "--bookmarks"],
        ["sync-from-git", "--branches"],
    ] {
        let output = dir.run_jj(args);
        assert!(!output.status.success());
        assert!(output.stderr.raw().contains("unresolved conflicts"));
        assert!(!output.stderr.raw().contains("Finished"));
    }
    assert_eq!(
        std::fs::read(dir.root().join(".git/index")).unwrap(),
        before
    );
}

#[test]
fn synchronization_waits_for_index_lock() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    let lock = dir.root().join(".git/index.lock");
    std::fs::write(&lock, b"existing git operation").unwrap();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        std::fs::remove_file(lock).unwrap();
    });
    let start = std::time::Instant::now();
    let output = dir.run_jj(["sync-to-git", "--bookmarks"]).success();
    assert!(output.stderr.raw().contains("Waiting for"));
    assert!(output.stderr.raw().contains("index.lock"));
    assert!(output.stderr.raw().contains("Finished kk -> Git"));
    assert!(start.elapsed() >= std::time::Duration::from_millis(350));
    thread.join().unwrap();
    assert!(!dir.root().join(".git/index.lock").exists());
    assert!(!dir.root().join(".git/index").exists());
}

#[test]
fn migration_preserves_independent_git_repository() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init", "--initial-branch=main"]);
    let head = std::fs::read(dir.root().join(".git/HEAD")).unwrap();
    dir.run_jj(["migrate"]).success();
    assert_eq!(std::fs::read(dir.root().join(".git/HEAD")).unwrap(), head);
    git(dir.root(), &["status", "--porcelain"]);
}

#[test]
fn import_reference_update_is_atomic_and_deletion_is_explicit() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["tag", "set", "v1", "-r", "@-"]).success();
    dir.run_jj(["commit", "-m", "second"]).success();
    dir.run_jj(["bookmark", "create", "branch", "-r", "@-"])
        .success();
    dir.run_jj(["sync-to-git", "--bookmarks", "--tags"])
        .success();
    git(dir.root(), &["tag", "-f", "v1", "branch"]);
    git(dir.root(), &["branch", "imported", "branch"]);
    let output = dir.run_jj(["sync-from-git", "--branches", "--tags"]);
    assert!(!output.status.success());
    assert!(!dir.run_jj(["log", "-r", "imported"]).status.success());
    dir.run_jj(["sync-from-git", "--branches", "--tags", "--force-tags"])
        .success();
    dir.run_jj(["log", "-r", "imported"]).success();
    git(dir.root(), &["branch", "-D", "imported"]);
    dir.run_jj(["sync-from-git", "--branches"]).success();
    dir.run_jj(["log", "-r", "imported"]).success();
    dir.run_jj(["sync-from-git", "--branches", "--delete-branches"])
        .success();
    assert!(!dir.run_jj(["log", "-r", "imported"]).status.success());
}

#[test]
fn multi_parent_commits_are_supported() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.run_jj(["commit", "-m", "left"]).success();
    dir.run_jj(["bookmark", "create", "left", "-r", "@-"])
        .success();
    dir.run_jj(["new", "root()"]).success();
    dir.run_jj(["commit", "-m", "right"]).success();
    dir.run_jj(["bookmark", "create", "right", "-r", "@-"])
        .success();
    dir.run_jj(["new", "left", "right", "-m", "merge"])
        .success();
    let id = dir
        .run_jj(["log", "-r", "@", "--no-graph", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    dir.run_jj(["sync-to-git", "::@"]).success();
    let raw = git(dir.root(), &["cat-file", "-p", &id]);
    assert_eq!(
        raw.lines()
            .filter(|line| line.starts_with("parent "))
            .count(),
        2
    );
    git(dir.root(), &["branch", "merge", &id]);
    dir.run_jj(["sync-from-git", "--branches"]).success();
    let imported = dir
        .run_jj(["log", "-r", "merge", "--no-graph", "-T", "commit_id"])
        .success();
    assert_eq!(imported.stdout.raw().trim(), id);
}

#[test]
fn conflicted_kk_commit_is_rejected() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.write_file("file", "base");
    dir.run_jj(["commit", "-m", "base"]).success();
    dir.run_jj(["bookmark", "create", "base", "-r", "@-"])
        .success();
    dir.write_file("file", "left");
    dir.run_jj(["commit", "-m", "left"]).success();
    dir.run_jj(["bookmark", "create", "left", "-r", "@-"])
        .success();
    dir.run_jj(["new", "base"]).success();
    dir.write_file("file", "right");
    dir.run_jj(["commit", "-m", "right"]).success();
    dir.run_jj(["bookmark", "create", "right", "-r", "@-"])
        .success();
    dir.run_jj(["new", "left", "right"]).success();
    let output = dir.run_jj(["sync-to-git", "@"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("conflicted commit"));
    assert!(git(dir.root(), &["for-each-ref"]).is_empty());
}

#[test]
fn unrepresentable_reference_names_are_rejected_atomically() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["bookmark", "create", "good", "-r", "@-"])
        .success();
    dir.run_jj(["bookmark", "create", r#""has space""#, "-r", "@-"])
        .success();
    let output = dir.run_jj(["sync-to-git", "--bookmarks"]);
    assert!(!output.status.success());
    assert!(git(dir.root(), &["for-each-ref"]).is_empty());
}

#[test]
fn reference_change_while_waiting_is_revalidated() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["bookmark", "create", "feature", "-r", "@-"])
        .success();
    dir.run_jj(["sync-to-git", "--bookmarks"]).success();
    let original = git(dir.root(), &["rev-parse", "feature"]);
    let tree = git(dir.root(), &["rev-parse", "feature^{tree}"]);
    let concurrent = git(
        dir.root(),
        &[
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.com",
            "commit-tree",
            &tree,
            "-p",
            &original,
            "-m",
            "concurrent change",
        ],
    );
    dir.run_jj(["commit", "-m", "second"]).success();
    dir.run_jj(["bookmark", "set", "feature", "-r", "@-"])
        .success();
    let root = dir.root().to_owned();
    let lock = root.join(".git/refs/heads/feature.lock");
    std::fs::write(&lock, format!("{concurrent}\n")).unwrap();
    let thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !root.join(".git/index.lock").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::rename(lock, root.join(".git/refs/heads/feature")).unwrap();
    });
    let output = dir.run_jj(["sync-to-git", "--bookmarks"]);
    thread.join().unwrap();
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("Refusing to overwrite"));
    assert_eq!(git(dir.root(), &["rev-parse", "feature"]), concurrent);
}

#[test]
fn synchronization_reports_consecutive_lock_waits() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    let path = dir.root().join(".git");
    let shallow = path.join("shallow.lock");
    let branch = path.join("refs/heads/feature.lock");
    std::fs::write(&shallow, []).unwrap();
    std::fs::write(&branch, []).unwrap();
    let child = env
        .new_jj_process()
        .current_dir(dir.root())
        .args(["sync-to-git", "--bookmarks"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut live = LiveCommand::new(child);
    let first = live.wait_for("shallow.lock");
    std::fs::remove_file(shallow).unwrap();
    let second = live.wait_for("Waiting for Git reference locks");
    std::fs::remove_file(branch).unwrap();
    let stderr = live.finish();
    assert!(first && second, "{stderr}");
}

#[test]
fn synchronization_reports_phases_and_keeps_stdout_machine_readable() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    dir.write_file("file", "content");
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["bookmark", "create", "feature", "-r", "@-"])
        .success();
    let exported = dir.run_jj(["sync-to-git", "--bookmarks"]).success();
    let summaries = dir
        .run_jj(["sync-to-git", "--bookmarks", "--no-progress"])
        .success();
    assert_eq!(summaries.stdout.raw(), exported.stdout.raw());
    assert!(!summaries.stderr.raw().contains("Starting kk -> Git"));
    assert!(summaries.stderr.raw().contains("Finished kk -> Git"));
    assert!(summaries.stderr.raw().contains("References published:"));
    assert!(!summaries.stderr.raw().contains("Copying Git objects"));
    assert!(exported.stderr.raw().contains("Git objects, reused"));
    for phase in [
        "Starting kk -> Git",
        "Resolving kk revisions",
        "Validating kk commits",
        "Checking Git index",
        "Scanning snapshot objects",
        "Copying Git objects",
        "Updating shallow boundaries",
        "Reading current Git reference IDs",
        "Preparing Git reference transaction",
        "Publishing Git references",
        "Finished kk -> Git",
    ] {
        assert!(
            exported.stderr.raw().contains(phase),
            "missing phase {phase}: {exported}"
        );
    }
    assert!(
        exported
            .stderr
            .raw()
            .contains("refs: 1 created, 0 updated, 0 deleted")
    );
    assert!(!exported.stdout.raw().trim().is_empty());
    assert!(
        exported
            .stdout
            .raw()
            .lines()
            .all(|line| line.len() == 40 && line.bytes().all(|byte| byte.is_ascii_hexdigit()))
    );
    let quiet = dir
        .run_jj(["--quiet", "sync-to-git", "--bookmarks"])
        .success();
    assert!(quiet.stderr.raw().is_empty(), "{quiet}");
    assert_eq!(quiet.stdout.raw(), exported.stdout.raw());
    let imported = dir.run_jj(["sync-from-git", "--branches"]).success();
    for phase in [
        "Starting Git -> kk",
        "Resolving Git revisions",
        "Validating Git commits",
        "Scanning snapshot objects",
        "Copying Git objects",
        "Importing commit metadata",
        "Rebuilding kk commit index",
        "Publishing imported commits",
        "Publishing kk bookmarks and tags",
        "Finished Git -> kk",
    ] {
        assert!(
            imported.stderr.raw().contains(phase),
            "missing phase {phase}: {imported}"
        );
    }
    assert!(imported.stdout.raw().is_empty());
    assert!(imported.stderr.raw().contains("0 objects copied"));
    let quiet = dir
        .run_jj(["--quiet", "sync-from-git", "--branches"])
        .success();
    assert!(quiet.stderr.raw().is_empty(), "{quiet}");
    assert!(quiet.stdout.raw().is_empty());
}

#[test]
fn quiet_suppresses_git_lock_wait_status() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    let lock = dir.root().join(".git/index.lock");
    std::fs::write(&lock, b"existing git operation").unwrap();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        std::fs::remove_file(lock).unwrap();
    });
    let output = dir
        .run_jj(["--quiet", "sync-to-git", "--bookmarks"])
        .success();
    thread.join().unwrap();
    assert!(output.stderr.raw().is_empty(), "{output}");
}

#[test_case("--quiet")]
#[test_case("--no-progress")]
#[test_case("--no-pager")]
fn repository_lock_wait_status(option: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.root().join(".kk/repo/maintenance.lock"))
        .unwrap();
    lock.lock().unwrap();
    let child = env
        .new_jj_process()
        .current_dir(dir.root())
        .args([option, "sync-from-git", "--branches"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut live = LiveCommand::new(child);
    let reported = if option == "--no-pager" {
        live.wait_for("maintenance.lock")
    } else {
        // Suppressed output cannot signal readiness. Hold past the display delay.
        std::thread::sleep(std::time::Duration::from_millis(850));
        false
    };
    lock.unlock().unwrap();
    let stderr = live.finish();
    if option == "--quiet" {
        assert!(stderr.is_empty(), "{stderr}");
    } else if option == "--no-progress" {
        assert!(!stderr.contains("maintenance.lock"), "{stderr}");
        assert!(stderr.contains("Finished Git -> kk"), "{stderr}");
    } else {
        assert!(reported, "{stderr}");
        assert_eq!(
            stderr
                .matches("Waiting for repository maintenance lock")
                .count(),
            1,
            "{stderr}"
        );
    }
}

#[test_case("sha1")]
#[test_case("sha256")]
fn export_initializes_an_ordinary_git_worktree(format: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", format, "repo"])
        .success();
    let dir = env.work_dir("repo");
    dir.write_file("file", "keep working contents");
    dir.run_jj(["commit", "-m", "first"]).success();
    assert!(!dir.root().join(".git").exists());
    let output = dir.run_jj(["sync-to-git"]).success();
    assert!(
        output
            .stderr
            .raw()
            .contains("Initializing ordinary Git repository")
    );
    assert_eq!(
        git(dir.root(), &["rev-parse", "--is-bare-repository"]),
        "false"
    );
    assert_eq!(
        git(dir.root(), &["rev-parse", "--is-inside-work-tree"]),
        "true"
    );
    assert_eq!(
        git(dir.root(), &["rev-parse", "--show-object-format"]),
        format
    );
    assert_eq!(
        Path::new(&git(dir.root(), &["rev-parse", "--show-toplevel"]))
            .canonicalize()
            .unwrap(),
        dir.root().canonicalize().unwrap()
    );
    let head = std::fs::read_to_string(dir.root().join(".git/HEAD")).unwrap();
    assert_eq!(head.trim(), output.stdout.raw().trim());
    assert_eq!(git(dir.root(), &["rev-parse", "HEAD"]), head.trim());
    assert_eq!(git(dir.root(), &["log", "-1", "--format=%s"]), "first");
    assert_eq!(
        git(dir.root(), &["show", "HEAD:file"]),
        "keep working contents"
    );
    assert!(!dir.root().join(".git/index").exists());
    let exclude = std::fs::read_to_string(dir.root().join(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/.kk/"));
    assert!(exclude.contains("/.jj/"));
    let status = git(dir.root(), &["status", "--porcelain"]);
    assert!(status.contains("file"));
    assert!(!status.contains(".kk/"));
    assert_eq!(
        std::fs::read_to_string(dir.root().join("file")).unwrap(),
        "keep working contents"
    );
}

#[test]
fn export_preserves_existing_bare_configuration() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init", "--bare", ".git"]);
    let config = std::fs::read(dir.root().join(".git/config")).unwrap();
    let head = std::fs::read(dir.root().join(".git/HEAD")).unwrap();
    dir.run_jj(["sync-to-git", "@"]).success();
    assert_eq!(
        std::fs::read(dir.root().join(".git/config")).unwrap(),
        config
    );
    assert_eq!(std::fs::read(dir.root().join(".git/HEAD")).unwrap(), head);
    assert_eq!(
        git(dir.root(), &["rev-parse", "--is-bare-repository"]),
        "true"
    );
}

#[test]
fn import_does_not_initialize_a_missing_git_repository() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    let output = dir.run_jj(["sync-from-git", "--branches"]);
    assert!(!output.status.success());
    assert!(!dir.root().join(".git").exists());
}

#[test]
fn repeated_export_preserves_head_and_index() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    dir.write_file("file", "first");
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["sync-to-git"]).success();
    git(dir.root(), &["read-tree", "HEAD"]);
    let head = std::fs::read(dir.root().join(".git/HEAD")).unwrap();
    let index = std::fs::read(dir.root().join(".git/index")).unwrap();
    dir.write_file("file", "second");
    dir.run_jj(["commit", "-m", "second"]).success();
    let output = dir.run_jj(["sync-to-git"]).success();
    assert_ne!(
        output.stdout.raw().trim(),
        String::from_utf8(head.clone()).unwrap().trim()
    );
    assert_eq!(std::fs::read(dir.root().join(".git/HEAD")).unwrap(), head);
    assert_eq!(std::fs::read(dir.root().join(".git/index")).unwrap(), index);
    assert_eq!(
        std::fs::read_to_string(dir.root().join("file")).unwrap(),
        "second"
    );
}

#[test_case("sha1")]
#[test_case("sha256")]
fn initial_export_includes_head_with_explicit_selection(format: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", format, "repo"])
        .success();
    let dir = env.work_dir("repo");
    dir.write_file("file", "first");
    dir.run_jj(["commit", "-m", "first"]).success();
    dir.run_jj(["tag", "set", "v1", "-r", "@-"]).success();
    dir.write_file("file", "second");
    dir.run_jj(["commit", "-m", "second"]).success();
    dir.run_jj(["sync-to-git", "--tags"]).success();
    assert_eq!(git(dir.root(), &["log", "-1", "--format=%s"]), "second");
    assert_eq!(
        git(dir.root(), &["describe", "--tags", "HEAD"]),
        "v1-1-g".to_owned() + &git(dir.root(), &["rev-parse", "--short", "HEAD"])
    );
    assert!(!dir.root().join(".git/index").exists());
}

#[test_case(false)]
#[test_case(true)]
fn initial_export_rejects_invalid_parents(merge: bool) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    if merge {
        dir.write_file("first", "first");
        dir.run_jj(["commit", "-m", "first"]).success();
        let first = dir
            .run_jj(["log", "-r", "@-", "--no-graph", "-T", "commit_id"])
            .success()
            .stdout
            .raw()
            .trim()
            .to_owned();
        dir.run_jj(["new", "root()"]).success();
        dir.write_file("second", "second");
        dir.run_jj(["commit", "-m", "second"]).success();
        dir.run_jj(["new", &first, "@-"]).success();
    }

    let output = dir.run_jj(["sync-to-git"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("one real parent"));
    assert!(!dir.root().join(".git").exists());
}

#[test]
fn legacy_virtual_views_are_preserved_and_rejected() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    git(dir.root(), &["init"]);
    let marker = dir.root().join(".git/kk-virtual.toml");
    std::fs::write(&marker, "depth = 1\n").unwrap();
    let head = std::fs::read(dir.root().join(".git/HEAD")).unwrap();
    for args in [
        vec!["sync-to-git"],
        vec!["sync-from-git", "--branches"],
        vec!["migrate"],
    ] {
        let output = dir.run_jj(args);
        assert!(!output.status.success());
        assert!(output.stderr.raw().contains("Legacy virtual Git view"));
        assert!(output.stderr.raw().contains("older kk version"));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "depth = 1\n");
        assert_eq!(std::fs::read(dir.root().join(".git/HEAD")).unwrap(), head);
    }

    dir.run_jj(["status"]).success();
}

#[test]
fn virtual_git_command_is_removed() {
    let env = TestEnvironment::default();
    let help = env.run_jj_in(".", ["--help"]).success();
    assert!(!help.stdout.raw().contains("virtual-git"));
    let output = env.run_jj_in(".", ["virtual-git", "generate"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("unrecognized subcommand"));
}
