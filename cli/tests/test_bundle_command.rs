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
fn test_bundle_lfs_uses_recorded_manifest() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    fs::create_dir_all(source.git_dir().join("info"))?;
    fs::write(source.git_dir().join("info/attributes"), "*.bin -filter\n")?;
    source.write_file("data.bin", "payload selected by sender size policy\n");
    source
        .run_jj([
            "describe",
            "-m",
            "Automatic LFS",
            "--config=snapshot.max-new-file-size=1",
        ])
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
        b"payload selected by sender size policy\n"
    );
    assert!(!target.git_dir().join("info/attributes").exists());
    Ok(())
}

fn sync_environment() -> TestEnvironment {
    let mut env = TestEnvironment::default();
    let bin = env.env_root().join("sync-bin");
    fs::create_dir(&bin).unwrap();
    fs::copy(
        assert_cmd::cargo::cargo_bin!("fake-ssh"),
        bin.join(if cfg!(windows) { "ssh.exe" } else { "ssh" }),
    )
    .unwrap();
    let paths = std::iter::once(bin)
        .chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ))
        .collect::<Vec<_>>();
    env.add_env_var("PATH", std::env::join_paths(paths).unwrap());
    env.add_env_var("KK_TEST_SYNC_BINARY", assert_cmd::cargo::cargo_bin!("kk"));
    env.add_env_var("KK_TEST_SYNC_CAPTURE", env.env_root().join("sync-input"));
    env.add_env_var(
        "KK_TEST_SYNC_BUNDLE_CAPTURE",
        env.env_root().join("sync-bundle"),
    );
    env
}

fn sync_destination(work: &TestWorkDir) -> String {
    format!("test-host:{}", work.root().display())
}

fn captured_sync_bundle(env: &TestEnvironment) -> Vec<u8> {
    let bytes = fs::read(env.env_root().join("sync-input")).unwrap();
    let request_size = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
    let mut position = 8 + request_size;
    // Protocol V2 streams commits, objects, and LFS in bounded lists.
    for _ in 0..3 {
        loop {
            let size =
                u64::from_le_bytes(bytes[position..position + 8].try_into().unwrap()) as usize;
            let chunk: Vec<serde_json::Value> =
                serde_json::from_slice(&bytes[position + 8..position + 8 + size]).unwrap();
            position += 8 + size;
            if chunk.is_empty() {
                break;
            }
        }
    }
    let transfer_size =
        u64::from_le_bytes(bytes[position..position + 8].try_into().unwrap()) as usize;
    let start = position + 8;
    let transfer: serde_json::Value =
        serde_json::from_slice(&bytes[start..start + transfer_size]).unwrap();
    let bundle = &bytes[start + transfer_size..];
    assert_eq!(bundle.len() as u64, transfer["bytes"].as_u64().unwrap());
    if !bundle.is_empty() {
        assert_eq!(&bundle[..8], b"KKBNDL\0\x03");
    }
    bundle.to_vec()
}

#[test]
fn test_bundle_sync_default_init_single_package_and_repeat() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitattributes", "*.bin filter=lfs\n");
    source.write_file("delete", "old");
    source.write_file("data.bin", b"first\0\xff");
    source.run_jj(["commit", "-m", "base"]).success();
    source.remove_file("delete");
    source.write_file("added", "new");
    source.write_file("data.bin", b"second\0\xfe");
    source.run_jj(["describe", "-m", "tip"]).success();
    let head = revision(&source, "@", "commit_id");
    let base = revision(&source, "@-", "commit_id");
    source.run_jj(["new", "root()", "-m", "side"]).success();
    source.write_file("side", "unselected");
    source.run_jj(["status"]).success();
    let side = revision(&source, "@", "commit_id");
    source.run_jj(["edit", &head]).success();
    // Historical payloads are unnecessary when only the current snapshot is sent.
    let encoded = source
        .run_jj(["file", "show", "-r", &base, "data.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let oid = Pointer::parse(encoded.as_bytes()).unwrap().oid.to_string();
    fs::remove_file(
        source
            .git_dir()
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid),
    )?;
    let target = env.work_dir("target 'quoted'; directory");
    let destination = sync_destination(&target);
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert_eq!(revision(&target, "@", "commit_id"), head);
    assert_eq!(revision(&target, "@-", "commit_id"), "0".repeat(40));
    assert!(
        target
            .run_jj(["log", "--ignore-working-copy", "-r", &base])
            .stderr
            .raw()
            .contains("doesn't exist")
    );
    assert_eq!(target.read_file("added"), "new");
    assert_eq!(target.read_file("data.bin"), b"second\0\xfe".as_slice());
    assert!(!target.root().join("delete").exists());
    assert!(!target.root().join("side").exists());
    assert!(
        target
            .run_jj(["log", "--ignore-working-copy", "-r", &side])
            .stderr
            .raw()
            .contains("doesn't exist")
    );
    assert!(!captured_sync_bundle(&env).is_empty());
    let operation = target.current_operation_id();
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(target.current_operation_id(), operation);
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
            .run_jj(["bookmark", "list"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    Ok(())
}

#[test]
fn test_bundle_sync_exact_selection_deepen_and_v3_apply() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    for name in ["a", "b", "c"] {
        source.write_file("file", name);
        source.run_jj(["commit", "-m", name]).success();
    }
    let a = revision(&source, "@---", "commit_id");
    let b = revision(&source, "@--", "commit_id");
    let c = revision(&source, "@-", "commit_id");
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", &c, "--no-edit"])
        .success();
    assert_eq!(
        revision(&target, &format!("parents({c})"), "commit_id"),
        "0".repeat(40)
    );
    fs::write(
        env.env_root().join("snapshot.kkbundle"),
        captured_sync_bundle(&env),
    )?;
    target.write_file("user-work", "unsaved");
    let before = revision(&target, "@", "commit_id");
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", &b, "--no-edit"])
        .success();
    assert_eq!(revision(&target, &format!("parents({c})"), "commit_id"), b);
    assert_eq!(
        revision(&target, &format!("parents({b})"), "commit_id"),
        "0".repeat(40)
    );
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", "::@-", "--no-edit"])
        .success();
    assert_eq!(revision(&target, &format!("parents({b})"), "commit_id"), a);
    assert_eq!(revision(&target, "@", "commit_id"), before);
    assert_eq!(target.read_file("user-work"), "unsaved");
    let operation = target.current_operation_id();
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", &c, "--no-edit"])
        .success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(target.current_operation_id(), operation);
    assert_eq!(revision(&target, &format!("parents({c})"), "commit_id"), b);

    env.run_jj_in(".", ["init", "applied"]).success();
    let applied = env.work_dir("applied");
    assert!(
        applied
            .run_jj([
                "bundle",
                "apply",
                "../snapshot.kkbundle",
                "--onto",
                "root()"
            ])
            .stderr
            .raw()
            .contains("cannot be replayed")
    );
    applied
        .run_jj(["bundle", "apply", "../snapshot.kkbundle"])
        .success();
    assert_eq!(revision(&applied, &c, "commit_id"), c);
    assert_eq!(
        revision(&applied, &format!("parents({c})"), "commit_id"),
        "0".repeat(40)
    );
    let operation = applied.current_operation_id();
    applied
        .run_jj(["bundle", "apply", "../snapshot.kkbundle"])
        .success();
    assert_eq!(applied.current_operation_id(), operation);
    // A crash after publication leaves a resumable journal and blocks normal reads.
    let journal = applied.root().join(".kk/repo/bundle-import-journal");
    fs::write(
        &journal,
        serde_json::to_vec(&serde_json::json!({
            "commits": [c], "boundaries": [c], "payloads": 0, "reindex": true,
        }))?,
    )?;
    assert!(
        applied
            .run_jj(["status"])
            .stderr
            .raw()
            .contains("Interrupted snapshot import")
    );
    applied
        .run_jj(["bundle", "apply", "../snapshot.kkbundle"])
        .success();
    assert!(!journal.exists());
    assert_eq!(applied.current_operation_id(), operation);
    Ok(())
}

#[test]
fn test_bundle_sync_rejects_old_protocol_before_initialization() -> TestResult {
    let env = sync_environment();
    let target = env.work_dir("uninitialized");
    let request = serde_json::to_vec(&serde_json::json!({
        "version": 1, "path": target.root(), "object_format": "sha1", "edit": null,
    }))?;
    let mut input = (request.len() as u64).to_le_bytes().to_vec();
    input.extend(request);
    let output = env
        .work_dir(".")
        .run_jj_with(|cmd| cmd.args(["bundle", "sync-receive"]).write_stdin(input));
    assert!(
        output
            .stderr
            .raw()
            .contains("Incompatible kk sync protocol")
    );
    assert!(!target.root().exists());
    Ok(())
}

#[test]
fn test_bundle_sync_chunked_object_inventory() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    for index in 0..4100 {
        source.write_file(format!("file-{index}"), format!("content {index}"));
    }
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert_eq!(
        revision(&target, "@", "commit_id"),
        revision(&source, "@", "commit_id")
    );
    assert_eq!(target.read_file("file-4099"), "content 4099");
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    Ok(())
}

#[test]
fn test_bundle_sync_selection_no_edit_and_saved_remote_work() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("one", "one");
    source.run_jj(["describe", "-m", "first"]).success();
    let first = revision(&source, "@", "commit_id");
    source.run_jj(["new", "root()", "-m", "second"]).success();
    source.write_file("two", "two");
    source.run_jj(["status"]).success();
    let second = revision(&source, "@", "commit_id");
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    target.run_jj(["describe", "-m", "remote-work"]).success();
    let before = revision(&target, "@", "commit_id");
    target.write_file("unfinished", "remote only");
    let destination = sync_destination(&target);
    source
        .run_jj([
            "bundle",
            "sync-to",
            &destination,
            "-r",
            "all()",
            "--no-edit",
        ])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), before);
    assert_eq!(target.read_file("unfinished"), "remote only");
    assert!(!target.root().join("two").exists());
    assert_eq!(revision(&target, &first, "commit_id"), first);
    assert_eq!(revision(&target, &second, "commit_id"), second);
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", "all()"])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), second);
    assert!(!target.root().join("unfinished").exists());
    assert_eq!(
        target
            .run_jj(["file", "show", "-r", "subject('remote-work')", "unfinished"])
            .success()
            .stdout
            .raw(),
        "remote only"
    );
    source.run_jj(["new", "root()", "-m", "outside"]).success();
    let selected = format!("{first}|{second}");
    assert!(
        source
            .run_jj(["bundle", "sync-to", &destination, "-r", &selected])
            .stderr
            .raw()
            .contains("use --no-edit")
    );
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", &first])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), first);
    // A zero-bundle retry must retain the source version even when snapshotting
    // local edits rewrites the remote's copy of that same commit.
    target.write_file("one", "remote rewrite");
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", &first])
        .success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(revision(&target, "@", "commit_id"), first);
    assert_eq!(target.read_file("one"), "one");
    assert_eq!(
        target
            .run_jj(["file", "show", "-r", "subject(first) ~ @", "one"])
            .success()
            .stdout
            .raw(),
        "remote rewrite"
    );
    Ok(())
}

#[test]
fn test_bundle_sync_lfs_only_and_lost_acknowledgement() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitattributes", "*.bin filter=lfs\n");
    source.write_file("data.bin", b"LFS contents\0\xff");
    source.run_jj(["describe", "-m", "LFS"]).success();
    let head = revision(&source, "@", "commit_id");
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    let failed = source.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-to", &destination])
            .env("KK_TEST_SYNC_DROP_ACK", "1")
    });
    assert!(!failed.status.success());
    assert!(
        failed
            .stderr
            .raw()
            .contains("remote may already have applied")
    );
    assert_eq!(revision(&target, "@", "commit_id"), head);
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    let encoded = source
        .run_jj(["file", "show", "data.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let pointer = Pointer::parse(encoded.as_bytes()).unwrap();
    let hash = pointer.oid.to_string();
    let cached = target
        .git_dir()
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    fs::remove_file(&cached)?;
    target.write_file("data.bin", &encoded);
    let operation = target.current_operation_id();
    source
        .run_jj(["bundle", "sync-to", &destination, "--no-edit"])
        .success();
    let bytes = captured_sync_bundle(&env);
    let size = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes[16..16 + size])?;
    assert_eq!(manifest["commits"].as_array().unwrap().len(), 1);
    assert_eq!(manifest["payloads"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(cached)?, b"LFS contents\0\xff");
    assert_eq!(target.read_file("data.bin"), encoded.as_bytes());
    assert_eq!(target.current_operation_id(), operation);
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(
        target.read_file("data.bin"),
        b"LFS contents\0\xff".as_slice()
    );
    Ok(())
}

#[test]
fn test_bundle_sync_destination_and_checkout_failures() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "incoming");
    source.run_jj(["describe", "-m", "incoming"]).success();
    let target = env.work_dir("target");
    fs::create_dir(target.root())?;
    target.write_file("keep", "existing directory");
    let destination = sync_destination(&target);
    assert!(
        source
            .run_jj(["bundle", "sync-to", &destination])
            .stderr
            .raw()
            .contains("nonempty")
    );
    assert!(!target.root().join(".kk").exists());
    env.run_jj_in(".", ["init", "--object-hash", "sha256", "different-hash"])
        .success();
    let other = sync_destination(&env.work_dir("different-hash"));
    assert!(
        source
            .run_jj(["bundle", "sync-to", &other])
            .stderr
            .raw()
            .contains("different object hash")
    );
    target.remove_file("keep");
    source
        .run_jj(["bundle", "sync-to", &destination, "--no-edit"])
        .success();
    // An ignored local file must not be overwritten or reported as fully synced.
    target.write_file(".gitignore", "file\n");
    target.write_file("file", "keep ignored contents");
    let failed = source.run_jj(["bundle", "sync-to", &destination]);
    assert!(failed.stderr.raw().contains("blocked by existing files"));
    assert_eq!(target.read_file("file"), "keep ignored contents");
    target
        .run_jj([
            "config",
            "set",
            "--repo",
            "revset-aliases.\"immutable_heads()\"",
            "all()",
        ])
        .success();
    let failed = source.run_jj(["bundle", "sync-to", &destination]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("target is immutable"));
    source
        .run_jj(["bundle", "sync-to", &destination, "--no-edit"])
        .success();
    Ok(())
}

#[test]
fn test_bundle_sync_from_init_snapshot_repeat_and_deepen() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source 'quoted'; directory"])
        .success();
    let source = env.work_dir("source 'quoted'; directory");
    source.write_file("file", "base");
    source.run_jj(["commit", "-m", "base"]).success();
    let base = revision(&source, "@-", "commit_id");
    source.write_file("file", "unsnapshotted remote edit");
    let target = env.work_dir("target");
    fs::create_dir(target.root())?;
    let remote = sync_destination(&source);
    target.run_jj(["bundle", "sync-from", &remote]).success();
    let head = revision(&source, "@", "commit_id");
    assert_eq!(revision(&target, "@", "commit_id"), head);
    assert_eq!(target.read_file("file"), "unsnapshotted remote edit");
    assert_eq!(revision(&target, "@-", "commit_id"), "0".repeat(40));
    assert!(!fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    let operation = target.current_operation_id();
    target.run_jj(["bundle", "sync-from", &remote]).success();
    assert!(fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    assert_eq!(target.current_operation_id(), operation);
    // Revsets and aliases belong to the source, not the receiver.
    source
        .run_jj(["config", "set", "--repo", "revset-aliases.history", "::@"])
        .success();
    let deepened = target
        .run_jj(["bundle", "sync-from", &remote, "-r", "history", "--no-edit"])
        .success();
    assert!(deepened.stderr.raw().contains("Synchronized 1 commits"));
    assert_eq!(revision(&target, "@-", "commit_id"), base);
    assert_eq!(revision(&target, "@", "commit_id"), head);
    let bytes = fs::read(env.env_root().join("sync-bundle"))?;
    assert_eq!(&bytes[..8], b"KKBNDL\0\x03");
    let size = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes[16..16 + size])?;
    // The manifest describes the entire selection; only missing objects are packed.
    assert_eq!(manifest["commits"].as_array().unwrap().len(), 2);
    assert!(
        target
            .run_jj(["bookmark", "list"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    assert!(
        target
            .run_jj(["remote", "list"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    // Subdirectories resolve to the enclosing local workspace.
    fs::create_dir(target.root().join("nested"))?;
    env.work_dir("target/nested")
        .run_jj(["bundle", "sync-from", &remote])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), head);
    Ok(())
}

#[test]
fn test_bundle_sync_from_selection_and_saved_local_work() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("one", "one");
    source.run_jj(["describe", "-m", "first"]).success();
    let first = revision(&source, "@", "commit_id");
    source.run_jj(["new", "root()", "-m", "second"]).success();
    source.write_file("two", "two");
    source.run_jj(["status"]).success();
    let second = revision(&source, "@", "commit_id");
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    target.run_jj(["describe", "-m", "local-work"]).success();
    let before = revision(&target, "@", "commit_id");
    target.write_file("unfinished", "local only");
    let remote = sync_destination(&source);
    target
        .run_jj(["bundle", "sync-from", &remote, "-r", "all()", "--no-edit"])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), before);
    assert_eq!(target.read_file("unfinished"), "local only");
    assert_eq!(revision(&target, &first, "commit_id"), first);
    assert!(!target.root().join("two").exists());
    target
        .run_jj(["bundle", "sync-from", &remote, "-r", "all()"])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), second);
    assert_eq!(
        target
            .run_jj(["file", "show", "-r", "subject(local-work)", "unfinished"])
            .success()
            .stdout
            .raw(),
        "local only"
    );
    source.run_jj(["new", "root()", "-m", "outside"]).success();
    let selected = format!("{first}|{second}");
    let failed = target.run_jj(["bundle", "sync-from", &remote, "-r", &selected]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("use --no-edit"));
    target
        .run_jj(["bundle", "sync-from", &remote, "-r", &first])
        .success();
    target.write_file("one", "local rewrite");
    target
        .run_jj(["bundle", "sync-from", &remote, "-r", &first])
        .success();
    assert!(fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    assert_eq!(revision(&target, "@", "commit_id"), first);
    assert_eq!(target.read_file("one"), "one");
    assert_eq!(
        target
            .run_jj(["file", "show", "-r", "subject(first) ~ @", "one"])
            .success()
            .stdout
            .raw(),
        "local rewrite"
    );
    Ok(())
}

#[test]
fn test_bundle_sync_from_lfs_repair_and_lost_acknowledgement() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitattributes", "*.bin filter=lfs\n");
    source.write_file("data.bin", b"LFS contents\0\xff");
    source.run_jj(["describe", "-m", "LFS"]).success();
    let head = revision(&source, "@", "commit_id");
    let remote = sync_destination(&source);
    let target = env.work_dir("target");
    fs::create_dir(target.root())?;
    let failed = target.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-from", &remote])
            .env("KK_TEST_SYNC_DROP_ACK", "1")
    });
    assert!(!failed.status.success());
    assert!(
        failed
            .stderr
            .raw()
            .contains("Local commits may already be published")
    );
    assert_eq!(revision(&target, "@", "commit_id"), head);
    target.run_jj(["bundle", "sync-from", &remote]).success();
    assert!(fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    let encoded = source
        .run_jj(["file", "show", "data.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let hash = Pointer::parse(encoded.as_bytes()).unwrap().oid.to_string();
    let cached = target
        .git_dir()
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    fs::remove_file(&cached)?;
    target.write_file("data.bin", &encoded);
    let operation = target.current_operation_id();
    target
        .run_jj(["bundle", "sync-from", &remote, "--no-edit"])
        .success();
    assert_eq!(fs::read(cached)?, b"LFS contents\0\xff");
    assert_eq!(target.read_file("data.bin"), encoded.as_bytes());
    assert_eq!(target.current_operation_id(), operation);
    // The receiver's cache is sufficient even if the source loses its payload.
    fs::remove_file(
        source
            .git_dir()
            .join("lfs/objects")
            .join(&hash[..2])
            .join(&hash[2..4])
            .join(&hash),
    )?;
    source.write_file("data.bin", &encoded);
    target.run_jj(["bundle", "sync-from", &remote]).success();
    assert!(fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    assert_eq!(
        target.read_file("data.bin"),
        b"LFS contents\0\xff".as_slice()
    );
    Ok(())
}

#[test]
fn test_bundle_sync_from_destinations_and_rejections() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "--object-hash", "sha256", "source"])
        .success();
    let source = env.work_dir("source");
    source.write_file("file", "incoming");
    source.run_jj(["describe", "-m", "incoming"]).success();
    let remote = sync_destination(&source);
    let target = env.work_dir("target");
    env.run_jj_in(".", ["-R", "target", "bundle", "sync-from", &remote])
        .success();
    assert_eq!(revision(&target, "@", "commit_id").len(), 64);
    assert_eq!(target.read_file("file"), "incoming");
    env.run_jj_in(".", ["init", "wrong-hash"]).success();
    let failed = env
        .work_dir("wrong-hash")
        .run_jj(["bundle", "sync-from", &remote]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("different object hash"));
    let occupied = env.work_dir("occupied");
    fs::create_dir(occupied.root())?;
    occupied.write_file("keep", "preserve");
    assert!(
        !occupied
            .run_jj(["bundle", "sync-from", &remote])
            .status
            .success()
    );
    assert!(!occupied.root().join(".kk").exists());
    assert_eq!(occupied.read_file("keep"), "preserve");
    for args in [
        vec!["--ignore-working-copy"],
        vec!["--no-integrate-operation"],
        vec!["--at-operation", "@"],
    ] {
        let failed =
            target.run_jj_with(|cmd| cmd.args(["bundle", "sync-from", &remote]).args(args));
        assert!(!failed.status.success());
        assert!(
            failed
                .stderr
                .raw()
                .contains("does not accept operation or working-copy overrides")
        );
    }
    for revset in ["none()", "root()", "absent_remote_name"] {
        assert!(
            !target
                .run_jj(["bundle", "sync-from", &remote, "-r", revset])
                .status
                .success()
        );
    }
    let absent = env.work_dir("absent-source");
    assert!(
        !target
            .run_jj(["bundle", "sync-from", &sync_destination(&absent)])
            .status
            .success()
    );
    assert!(!absent.root().exists());
    let uninitialized = env.work_dir("old-protocol-target");
    fs::create_dir(uninitialized.root())?;
    let failed = uninitialized.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-from", &remote])
            .env("KK_TEST_SYNC_OLD_PROTOCOL", "1")
    });
    assert!(!failed.status.success());
    assert!(
        failed
            .stderr
            .raw()
            .contains("Incompatible remote kk sync protocol")
    );
    assert!(!uninitialized.root().join(".kk").exists());
    Ok(())
}

#[test]
fn test_bundle_sync_from_truncated_transfer_and_checkout_failures() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "incoming");
    source.run_jj(["describe", "-m", "incoming"]).success();
    let remote = sync_destination(&source);
    let head = revision(&source, "@", "commit_id");
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    let before = target.current_operation_id();
    let failed = target.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-from", &remote])
            .env("KK_TEST_SYNC_TRUNCATE", "1")
    });
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("Truncated sync bundle"));
    assert_eq!(target.current_operation_id(), before);
    assert!(!target.run_jj(["log", "-r", &head]).status.success());
    target
        .run_jj(["bundle", "sync-from", &remote, "--no-edit"])
        .success();
    target.write_file(".gitignore", "file\n");
    target.write_file("file", "keep ignored contents");
    let failed = target.run_jj(["bundle", "sync-from", &remote]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("blocked by existing files"));
    assert_eq!(target.read_file("file"), "keep ignored contents");
    target
        .run_jj([
            "config",
            "set",
            "--repo",
            "revset-aliases.\"immutable_heads()\"",
            "all()",
        ])
        .success();
    let failed = target.run_jj(["bundle", "sync-from", &remote]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("target is immutable"));
    target
        .run_jj(["bundle", "sync-from", &remote, "--no-edit"])
        .success();
    Ok(())
}

#[test]
fn test_bundle_sync_from_resumes_published_imports_on_both_ends() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "incoming");
    source.run_jj(["describe", "-m", "incoming"]).success();
    let head = revision(&source, "@", "commit_id");
    let remote = sync_destination(&source);
    env.run_jj_in(".", ["-R", "target", "bundle", "sync-from", &remote])
        .success();
    let target = env.work_dir("target");
    let operation = target.current_operation_id();
    target.write_file("unfinished", "unsnapshotted local work");
    // Model a crash after graph publication but before removing the import journal.
    let journal = serde_json::to_vec(&serde_json::json!({
        "commits": [head], "boundaries": [], "payloads": 0, "reindex": false,
    }))?;
    for work in [&source, &target] {
        fs::write(work.root().join(".kk/repo/bundle-import-journal"), &journal)?;
        let failed = work.run_jj(["status"]);
        assert!(!failed.status.success());
        assert!(failed.stderr.raw().contains("Interrupted snapshot import"));
    }

    target
        .run_jj(["bundle", "sync-from", &remote, "--no-edit"])
        .success();
    assert_eq!(target.current_operation_id(), operation);
    assert_eq!(target.read_file("unfinished"), "unsnapshotted local work");
    assert!(fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    for work in [&source, &target] {
        assert!(!work.root().join(".kk/repo/bundle-import-journal").exists());
        assert_eq!(revision(work, "@", "commit_id"), head);
    }
    Ok(())
}

#[test]
fn test_bundle_apply_rebuilds_missing_index() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "payload");
    source.run_jj(["describe", "-m", "source"]).success();
    let head = revision(&source, "@", "commit_id");
    source
        .run_jj(["bundle", "pack", "root()..@", "../cache.kkbundle"])
        .success();
    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    for name in ["segments", "op_links", "changed_paths"] {
        fs::remove_dir_all(target.root().join(".kk/repo/index").join(name))?;
    }
    target
        .run_jj(["bundle", "apply", "../cache.kkbundle"])
        .success();
    assert_eq!(revision(&target, &head, "commit_id"), head);
    Ok(())
}
