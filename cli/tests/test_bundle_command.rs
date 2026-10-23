// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use jj_lib::lfs::Pointer;
use testutils::TestResult;

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

fn revision(work: &TestWorkDir, rev: &str, template: &str) -> String {
    work.run_jj([
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        rev,
        "-T",
        template,
    ])
    .success()
    .stdout
    .raw()
    .to_owned()
}

#[test]
fn test_bundle_cli_restore_preserves_workspace_and_metadata_without_headers() -> TestResult {
    let env = TestEnvironment::default();
    env.add_config("git.write-change-id-header = false");
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitattributes", "*.bin filter=lfs\n");
    source.write_file("data.bin", b"first payload\0\r\n");
    source.write_file("text", "first\n");
    source.run_jj(["commit", "-m", "base"]).success();
    let base = revision(&source, "@-", "commit_id");
    source.write_file("data.bin", b"second payload\0\n");
    source.write_file("text", "second\n");
    source.run_jj(["describe", "-m", "next"]).success();
    let head = revision(&source, "@", "commit_id");
    let identity = revision(&source, "@", "change_id");
    source
        .run_jj(["bundle", "pack", "root()..@", "../test.kkbundle"])
        .success();
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    target.write_file("user-work", "unfinished\n");
    target.run_jj(["status"]).success();
    let before = revision(&target, "@", "commit_id");
    let config = target.root().join(".kk/repo/store/git/config");
    let config_before = fs::read(&config)?;
    target
        .run_jj(["bundle", "apply", "../test.kkbundle"])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), before);
    assert_eq!(revision(&target, &head, "change_id"), identity);
    assert_eq!(
        revision(&target, &format!("parents({head})"), "commit_id"),
        base
    );
    assert_eq!(fs::read(target.root().join("user-work"))?, b"unfinished\n");
    assert!(!target.root().join("text").exists());
    assert_eq!(fs::read(config)?, config_before);
    assert!(
        target
            .run_jj(["remote", "list"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    assert!(
        target
            .run_jj(["bookmark", "list", "--all-remotes"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    let operation = target.current_operation_id();
    target
        .run_jj(["bundle", "apply", "../test.kkbundle"])
        .success();
    assert_eq!(target.current_operation_id(), operation);
    // LFS payloads must be available without a remote or a transfer command.
    target.run_jj(["edit", &base]).success();
    assert_eq!(
        fs::read(target.root().join("data.bin"))?,
        b"first payload\0\r\n"
    );
    target.run_jj(["edit", &head]).success();
    assert_eq!(
        fs::read(target.root().join("data.bin"))?,
        b"second payload\0\n"
    );
    Ok(())
}

#[test]
fn test_bundle_cli_replay_conflicts_and_divergence() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "base\n");
    source.run_jj(["commit", "-m", "base"]).success();
    source.write_file("file", "incoming\n");
    source.run_jj(["describe", "-m", "change"]).success();
    let incoming = revision(&source, "@", "commit_id");
    let change = revision(&source, "@", "change_id");
    source
        .run_jj(["bundle", "pack", "@", "../replay.kkbundle"])
        .success();
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    target.write_file("file", "destination\n");
    target.run_jj(["describe", "-m", "destination"]).success();
    let before = revision(&target, "@", "commit_id");
    let operation = target.current_operation_id();
    let failed = target.run_jj(["bundle", "apply", "../replay.kkbundle"]);
    assert!(failed.stderr.raw().contains("Original parent"));
    assert_eq!(target.current_operation_id(), operation);
    let applied = target
        .run_jj(["bundle", "apply", "../replay.kkbundle", "--onto", "@"])
        .success();
    assert!(applied.stderr.raw().contains("contain conflicts"));
    assert_eq!(revision(&target, "@", "commit_id"), before);
    assert_eq!(fs::read(target.root().join("file"))?, b"destination\n");
    let result = revision(&target, &change, "commit_id");
    assert_ne!(result, incoming);
    assert_eq!(
        revision(
            &target,
            &change,
            "parents.map(|c| c.commit_id()).join(\"\")"
        ),
        before
    );
    assert_eq!(revision(&target, &change, "conflict"), "true");
    // Applying another rewrite preserves both versions of the change.
    target
        .run_jj(["bundle", "apply", "../replay.kkbundle", "--onto", "root()"])
        .success();
    assert_eq!(
        revision(&target, &format!("change_id({change})"), "divergent"),
        "truetrue"
    );
    assert_eq!(revision(&target, "@", "commit_id"), before);
    Ok(())
}

#[test]
fn test_bundle_cli_sha256_and_hash_mismatch() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(
        ".",
        ["init", "--config=git.object-hash=\"sha256\"", "source"],
    )
    .success();
    let source = env.work_dir("source");
    source.write_file("file", "sha256\n");
    source.run_jj(["describe", "-m", "sha256"]).success();
    let id = revision(&source, "@", "commit_id");
    assert_eq!(id.len(), 64);
    source
        .run_jj(["bundle", "pack", "@", "../sha256.kkbundle"])
        .success();
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    let failed = target.run_jj(["bundle", "apply", "../sha256.kkbundle"]);
    assert!(failed.stderr.raw().contains("hash algorithms differ"));
    env.run_jj_in(
        ".",
        ["init", "--config=git.object-hash=\"sha256\"", "target256"],
    )
    .success();
    let target256 = env.work_dir("target256");
    target256
        .run_jj(["bundle", "apply", "../sha256.kkbundle"])
        .success();
    assert_eq!(revision(&target256, &id, "commit_id"), id);
    Ok(())
}

#[test]
fn test_bundle_lfs_uses_sender_attribute_decisions() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    fs::create_dir_all(source.git_dir().join("info"))?;
    fs::write(
        source.git_dir().join("info/attributes"),
        "*.bin filter=lfs\n",
    )?;
    source.write_file("data.bin", "payload selected by sender info attributes\n");
    source
        .run_jj(["describe", "-m", "LFS from local rules"])
        .success();
    let id = revision(&source, "@", "commit_id");
    let encoded = source
        .run_jj(["file", "show", "data.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let pointer = Pointer::parse(encoded.as_bytes()).unwrap();
    source
        .run_jj(["bundle", "pack", "@", "../local-lfs.kkbundle"])
        .success();
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    target
        .run_jj(["bundle", "apply", "../local-lfs.kkbundle"])
        .success();
    assert_eq!(revision(&target, &id, "commit_id"), id);
    let hash = pointer.oid.to_string();
    let cached = target
        .git_dir()
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    assert_eq!(
        fs::read(cached)?,
        b"payload selected by sender info attributes\n"
    );
    assert!(!target.git_dir().join("info/attributes").exists());
    Ok(())
}
