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
    // The bundle supplies local objects without materializing new paths.
    target.run_jj(["edit", &base]).success();
    assert!(Pointer::parse(target.read_file("data.bin").as_slice()).is_some());
    target.run_jj(["lfs", "checkout", "data.bin"]).success();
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
    assert!(!failed.status.success());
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
    configure_sync_transport(&mut env);
    env
}

pub(super) fn configure_sync_transport(env: &mut TestEnvironment) {
    let bin = env.env_root().join("sync-bin");
    fs::create_dir(&bin).unwrap();
    let ssh = crate::common::test_binary!("fake-ssh");
    fs::copy(ssh, bin.join(if cfg!(windows) { "ssh.exe" } else { "ssh" })).unwrap();
    let paths = std::iter::once(bin)
        .chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ))
        .collect::<Vec<_>>();
    env.add_env_var("PATH", std::env::join_paths(paths).unwrap());
    let binary = crate::common::test_binary!("kk");
    env.add_env_var("KK_TEST_SYNC_BINARY", binary);
    env.add_env_var("KK_TEST_SYNC_CAPTURE", env.env_root().join("sync-input"));
    env.add_env_var(
        "KK_TEST_SYNC_BUNDLE_CAPTURE",
        env.env_root().join("sync-bundle"),
    );
}

#[test]
fn progress_while_receiving_bundle_preserves_protocol() {
    let mut env = sync_environment();
    env.add_env_var("KK_TEST_SYNC_PAUSE", "1");
    env.run_jj_in(".", ["init", "source"]).success();
    env.run_jj_in(".", ["init", "target"]).success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    source.write_file("file", "content");
    source.run_jj(["status"]).success();
    let dest = sync_destination(&source);
    let out = target.run_jj(["bundle", "sync-from", &dest]).success();
    let stderr = out.stderr.raw();
    assert!(
        stderr.contains("Receiving bundle") && stderr.contains("/s"),
        "{out}"
    );
    assert!(!stderr.contains("Sending one bundle"), "{out}");
    assert!(!stderr.contains(['\r', '\x1b']));
    assert_eq!(target.read_file("file"), "content");
    assert_eq!(
        revision(&target, "@", "commit_id"),
        revision(&source, "@", "commit_id")
    );
}

fn sync_destination(work: &TestWorkDir) -> String {
    format!("test-host:{}", work.root().display())
}

pub(super) fn captured_sync_bundle(env: &TestEnvironment) -> Vec<u8> {
    let bytes = fs::read(env.env_root().join("sync-input")).unwrap();
    let request_size = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
    let request: serde_json::Value = serde_json::from_slice(&bytes[8..8 + request_size]).unwrap();
    let mut position = 8 + request_size;
    // The sync protocol streams commits, objects, and LFS in bounded lists.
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
    if request["version"] == 7 {
        let mut modules = 0;
        loop {
            let size =
                u64::from_le_bytes(bytes[position..position + 8].try_into().unwrap()) as usize;
            let chunk: Vec<serde_json::Value> =
                serde_json::from_slice(&bytes[position + 8..position + 8 + size]).unwrap();
            position += 8 + size;
            if chunk.is_empty() {
                break;
            }
            modules += chunk.len();
        }
        for _ in 0..3 * modules {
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
    }
    let transfer_size =
        u64::from_le_bytes(bytes[position..position + 8].try_into().unwrap()) as usize;
    let start = position + 8;
    let transfer: serde_json::Value =
        serde_json::from_slice(&bytes[start..start + transfer_size]).unwrap();
    let bundle = &bytes[start + transfer_size..];
    assert_eq!(bundle.len() as u64, transfer["bytes"].as_u64().unwrap());
    if !bundle.is_empty() {
        assert_eq!(&bundle[..8], b"KKBNDL\0\x04");
    }
    bundle.to_vec()
}

#[test]
fn test_sync_current_captures_snapshot_and_preserves_destination_work() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    env.run_jj_in(".", ["init", "pool"]).success();
    let pool = env.work_dir("pool");
    pool.run_jj(["workspace", "add", "../target"]).success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    source.write_file("source.txt", "captured");
    target.write_file("remote.txt", "unsaved remote work");
    let destination = sync_destination(&target);

    let output = source
        .run_jj_with(|cmd| {
            cmd.args(["sync-current", &destination])
                .env("KK_TEST_SYNC_EDIT_SOURCE", source.root().join("source.txt"))
        })
        .success();
    let result: serde_json::Value = serde_json::from_str(output.stdout.raw())?;
    let input = result["source_commit"].as_str().unwrap();
    let child = result["remote_commit"].as_str().unwrap();
    assert_eq!(revision(&source, "@", "commit_id"), input);
    assert_eq!(revision(&target, "@", "commit_id"), child);
    assert_eq!(revision(&target, "@-", "commit_id"), input);
    assert_ne!(child, input);
    assert_eq!(target.read_file("source.txt"), "captured");
    assert_eq!(source.read_file("source.txt"), "written after snapshot");
    assert!(!target.root().join("remote.txt").exists());
    assert_eq!(
        target
            .run_jj(["file", "show", "-r", "files(remote.txt)", "remote.txt"])
            .success()
            .stdout
            .raw(),
        "unsaved remote work",
    );

    let failed = source.run_jj_with(|cmd| {
        cmd.args(["sync-current", &destination])
            .env("KK_TEST_SYNC_DROP_ACK", "1")
    });
    assert!(!failed.status.success());
    assert!(failed.stdout.raw().is_empty());
    assert_eq!(target.read_file("source.txt"), "written after snapshot");
    source.run_jj(["sync-current", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    Ok(())
}

#[test]
fn test_sync_current_selects_parent_beyond_remote_shallow_boundary() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    source.write_file("file", "release");
    source.run_jj(["commit", "-m", "release"]).success();
    source
        .run_jj(["bookmark", "create", "main", "-r", "@-"])
        .success();
    let release = revision(&source, "main", "commit_id");
    source.write_file("file", "development");
    source.run_jj(["sync-current", &destination]).success();
    let current = revision(&source, "@", "commit_id");
    assert_eq!(revision(&target, "@-", "commit_id"), current);
    let missing = target.run_jj(["new", &release]);
    assert!(missing.stderr.raw().contains("doesn't exist"), "{missing}");

    source.write_file("file", "local edits");
    let output = source
        .run_jj(["sync-current", "-r", &release, &destination])
        .success();
    let result: serde_json::Value = serde_json::from_str(output.stdout.raw())?;
    assert_eq!(result["source_commit"], release);
    assert_eq!(result["remote_commit"], revision(&target, "@", "commit_id"));
    assert_eq!(revision(&target, "@-", "commit_id"), release);
    assert_eq!(
        revision(&target, &format!("{current}-"), "commit_id"),
        release
    );
    assert_eq!(target.read_file("file"), "release");
    assert_eq!(revision(&source, "@", "commit_id"), current);
    assert_eq!(revision(&source, "main", "commit_id"), release);
    assert_eq!(source.read_file("file"), "local edits");

    source
        .run_jj(["sync-current", &destination, "--revision", "main"])
        .success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(revision(&target, "@-", "commit_id"), release);

    source
        .run_jj(["sync-current", "-r", "@", &destination])
        .success();
    assert_eq!(revision(&target, "@-", "commit_id"), current);
    assert_eq!(target.read_file("file"), "development");
    assert_eq!(revision(&source, "@", "commit_id"), current);
    assert_eq!(source.read_file("file"), "local edits");
    Ok(())
}

#[test]
fn test_sync_current_rejects_invalid_revision_before_ssh() {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let destination = sync_destination(&env.work_dir("target"));
    for (rev, message) in [
        ("missing", "doesn't exist"),
        ("none()", "didn't resolve to any revisions"),
        ("@ | root()", "resolved to more than one revision"),
        ("root()", "non-root commit"),
    ] {
        let failed = source.run_jj(["sync-current", "-r", rev, &destination]);
        assert!(!failed.status.success());
        assert!(failed.stderr.raw().contains(message), "{failed}");
        assert!(failed.stdout.raw().is_empty());
        assert!(!env.env_root().join("sync-input").exists());
    }
}

#[test]
fn test_sync_current_reports_missing_lfs_and_hydrates_on_retry() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let data = b"payload\0\xff";
    source.write_file(".gitattributes", "*.bin filter=lfs\n");
    source.write_file("asset.bin", data);
    source.run_jj(["status"]).success();
    let encoded = source.run_jj(["file", "show", "asset.bin"]).success();
    let hash = Pointer::parse(encoded.stdout.raw().as_bytes())
        .unwrap()
        .oid
        .to_string();
    let cache_path = source
        .git_dir()
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    source.write_file("asset.bin", encoded.stdout.raw());
    fs::remove_file(&cache_path)?;

    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    let output = source.run_jj(["sync-current", &destination]).success();
    assert!(
        output
            .stderr
            .raw()
            .contains("LFS file asset.bin remains a pointer")
    );
    assert!(Pointer::parse(target.read_file("asset.bin").as_slice()).is_some());

    fs::write(&cache_path, data)?;
    let output = source.run_jj(["sync-current", &destination]).success();
    assert!(!output.stderr.raw().contains("remains a pointer"));
    assert_eq!(target.read_file("asset.bin"), data.as_slice());

    fs::write(&cache_path, b"corrupt")?;
    let failed = source.run_jj(["sync-current", &destination]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("Invalid LFS object"));
    Ok(())
}

#[test_case::test_case(false; "direct")]
#[test_case::test_case(true; "nested")]
fn test_sync_current_uses_module_pin_from_either_cache(nested: bool) -> TestResult {
    use jj_lib::metadata::ROOT;
    use jj_lib::submodule::managed::ManagedModules;

    let env = sync_environment();
    let upstream = env.env_root().join("module.git");
    let module = testutils::git::init_bare(&upstream);
    let pin =
        testutils::git::add_commit(&module, "refs/heads/main", "file", b"at pin", "module", &[])
            .commit_id;
    if nested {
        let declared = testutils::git::add_commit(
            &module,
            "refs/heads/main",
            ".gitmodules",
            format!(
                "[submodule \"nested\"]\npath = nested\nurl = {}\n",
                upstream.display()
            )
            .as_bytes(),
            "nested declaration",
            &[pin],
        )
        .commit_id;
        let mut tree = module.find_commit(declared)?.tree()?.edit()?;
        tree.upsert("nested", gix::object::tree::EntryKind::Commit, pin)?;
        let tree = tree.write()?.detach();
        testutils::git::write_commit(&module, "refs/heads/main", tree, "nested pin", &[declared]);
    }
    testutils::git::set_symbolic_reference(&module, "HEAD", "refs/heads/main");
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source
        .run_jj(["submodule", "add", upstream.to_str().unwrap(), "child"])
        .success();
    if nested {
        source
            .run_jj(["submodule", "load", "--recursive", "child"])
            .success();
    }
    source.run_jj(["submodule", "unload", "child"]).success();
    assert!(!source.root().join("child/file").exists());

    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    drop(module);
    fs::remove_dir_all(&upstream)?;
    source.run_jj(["sync-current", &destination]).success();
    assert_eq!(target.read_file("child/file"), "at pin");
    if nested {
        assert_eq!(target.read_file("child/nested/file"), "at pin");
    }

    let path = source.root().join(".kk/repo");
    let settings = testutils::user_settings();
    let factories = jj_lib::default_backend_factories::default_backend_factories();
    let loader = factories.load_repo(&settings, &path)?;
    let registry = ManagedModules::new(path, ROOT, loader.owner_metadata().unwrap().clone());
    let module = registry
        .find(ROOT, "child", upstream.to_str().unwrap())?
        .unwrap();
    let native = registry.git_store_path(module.id)?;
    fs::rename(&native, env.env_root().join("module-cache"))?;

    source.run_jj(["sync-current", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(target.read_file("child/file"), "at pin");
    if nested {
        assert_eq!(target.read_file("child/nested/file"), "at pin");
    }

    let empty = env.work_dir("without-module-cache");
    let output = source
        .run_jj(["sync-current", &sync_destination(&empty)])
        .success();
    assert!(
        output
            .stderr
            .raw()
            .contains("Submodule child remains unloaded because pin")
    );
    assert!(!empty.root().join("child/file").exists());
    assert_eq!(
        revision(&empty, "@-", "commit_id"),
        revision(&source, "@", "commit_id")
    );
    Ok(())
}

#[test_case::test_case(true; "parent available behind owner boundary")]
#[test_case::test_case(false; "parent pruned")]
fn test_sync_current_recovers_linear_module_baseline(local_parent: bool) -> TestResult {
    use jj_lib::backend::CommitId;
    use jj_lib::metadata::ROOT;
    use jj_lib::submodule::managed::ManagedModules;
    use testutils::git;

    let env = sync_environment();
    let upstream = env.env_root().join("module.git");
    let url = upstream.to_str().unwrap();
    let module = git::init_bare(&upstream);
    let branch = "refs/heads/main";
    let base = git::add_commit(&module, branch, "file", b"before", "base", &[]);
    let tip = git::add_commit(&module, branch, "file", b"after", "tip", &[base.commit_id]);
    git::set_symbolic_reference(&module, "HEAD", branch);
    let pin = tip.commit_id.to_string();
    let id = CommitId::from_bytes(tip.commit_id.as_bytes());
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.run_jj(["submodule", "add", url, "child"]).success();
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    source.run_jj(["sync-current", &destination]).success();
    let before = revision(&source, "@", "commit_id");
    let store_for = |work: &TestWorkDir| -> TestResult<_> {
        let path = work.root().join(".kk/repo");
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader = factories.load_repo(&settings, &path)?;
        let registry = ManagedModules::new(path, ROOT, loader.owner_metadata().unwrap().clone());
        let descriptor = registry.find(ROOT, "child", url)?.unwrap();
        let store = registry.load_store(descriptor.id, &settings)?;
        let owner = loader.owner_metadata().unwrap();
        owner.begin()?;
        jj_lib::git::get_git_backend(&store)?.history_state()?;
        owner.abort();
        Ok(store)
    };

    source.run_jj(["shallow"]).success();
    let original = {
        let store = store_for(&source)?;
        let backend = jj_lib::git::get_git_backend(&store)?;
        let native = backend.git_repo();
        assert!(native.find_commit(base.commit_id).is_err());
        let original = jj_lib::patch::saved(backend, &id)?.unwrap();
        // Simulate an old boundary without the comparison data saved by current kk.
        native
            .find_reference(&format!("refs/jj/patch/{pin}"))?
            .delete()?;
        if local_parent {
            let parent = module.find_commit(base.commit_id)?;
            assert_eq!(
                native.write_object(parent.decode()?)?.detach(),
                base.commit_id
            );
            fs::remove_file(backend.git_repo_path().join("shallow"))?;
        }
        original
    };
    // Even with the pin checked out, the receiver can lack its comparison data.
    {
        let store = store_for(&target)?;
        let native = jj_lib::git::get_git_backend(&store)?.git_repo();
        native
            .find_reference(&format!("refs/jj/patch/{pin}"))?
            .delete()?;
    }
    if !local_parent {
        let failed = source.run_jj(["sync-current", &destination]);
        assert!(!failed.status.success());
        assert!(
            failed
                .stderr
                .raw()
                .contains("Cannot preserve the original patch"),
            "{failed}"
        );
        assert!(failed.stderr.raw().contains("kk submodule load --revision"));
        let offline = env.env_root().join("offline");
        fs::rename(&upstream, &offline)?;
        let repair = ["submodule", "load", "--revision", &pin, "child"];
        assert!(!source.run_jj(repair).status.success());
        assert_eq!(revision(&source, "@", "commit_id"), before);
        fs::rename(&offline, &upstream)?;
        source.run_jj(repair).success();
    }
    drop(module);
    fs::remove_dir_all(&upstream)?;
    source.run_jj(["sync-current", &destination]).success();
    assert_eq!(target.read_file("child/file"), "after");
    assert_eq!(revision(&source, "@", "commit_id"), before);
    assert_eq!(revision(&target, "@-", "commit_id"), before);
    let repaired = store_for(&target)?;
    assert_eq!(
        jj_lib::patch::saved(jj_lib::git::get_git_backend(&repaired)?, &id)?.as_ref(),
        Some(&original)
    );
    let store = store_for(&source)?;
    let backend = jj_lib::git::get_git_backend(&store)?;
    assert_eq!(
        backend.missing_parent_ids(&id)?,
        [CommitId::from_bytes(base.commit_id.as_bytes())]
    );
    let fresh = env.work_dir("fresh");
    source
        .run_jj(["sync-current", &sync_destination(&fresh)])
        .success();
    let received = store_for(&fresh)?;
    let baseline = jj_lib::patch::saved(jj_lib::git::get_git_backend(&received)?, &id)?.unwrap();
    assert_eq!(
        baseline.copy_trees(20)?[0],
        jj_lib::backend::TreeId::from_bytes(base.tree_id.as_bytes())
    );
    assert_eq!(baseline, original);
    assert_eq!(Some(baseline), jj_lib::patch::saved(backend, &id)?);
    assert_eq!(
        backend.git_repo().find_commit(base.commit_id).is_ok(),
        local_parent
    );
    Ok(())
}

#[test]
fn test_sync_preserves_snapshots_with_unusable_declarations() -> TestResult {
    let env = sync_environment();
    let upstream = env.env_root().join("module.git");
    let module = testutils::git::init_bare(&upstream);
    testutils::git::add_commit(
        &module,
        "refs/heads/main",
        "file",
        b"cached child",
        "initial",
        &[],
    );
    testutils::git::set_symbolic_reference(&module, "HEAD", "refs/heads/main");
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source
        .run_jj(["submodule", "add", upstream.to_str().unwrap(), "child"])
        .success();
    let declaration = String::from_utf8(source.read_file(".gitmodules").to_vec())?;
    let mixed = format!("{declaration}{declaration}[submodule \"broken\"]\npath = ../outside\n");
    source
        .run_jj(["commit", "-m", "valid declaration"])
        .success();
    source.write_file(".gitmodules", &mixed);
    let valid = revision(&source, "@-", "commit_id");
    drop(module);
    fs::remove_dir_all(&upstream)?;
    let build = env.work_dir("build");
    source
        .run_jj(["sync-current", &sync_destination(&build)])
        .success();
    assert_eq!(build.read_file("child/file"), "cached child");

    let legacy = env.work_dir("legacy");
    fs::create_dir(legacy.root())?;
    pollster::block_on(jj_lib::workspace::Workspace::init_internal_git(
        &testutils::user_settings(),
        legacy.root(),
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
    ))?;
    legacy
        .run_jj(["bundle", "sync-from", &sync_destination(&source)])
        .success();
    assert_eq!(legacy.read_file(".gitmodules"), mixed.as_bytes());
    assert!(!legacy.root().join("child/file").exists());

    let target = env.work_dir("target");
    let dest = sync_destination(&target);
    source
        .run_jj(["bundle", "sync-to", &dest, "-r", "all()"])
        .success();
    assert_eq!(target.read_file(".gitmodules"), mixed.as_bytes());
    // Malformed syntax in the selected tip must survive both checkout and forwarding.
    let malformed = "[submodule \"unfinished\n";
    source.write_file(".gitmodules", malformed);
    target
        .run_jj([
            "bundle",
            "sync-from",
            &sync_destination(&source),
            "-r",
            "all()",
        ])
        .success();
    assert_eq!(target.read_file(".gitmodules"), malformed.as_bytes());
    let tip = revision(&source, "@", "commit_id");
    assert_eq!(revision(&target, "@", "commit_id"), tip);
    assert_eq!(revision(&target, &valid, "commit_id"), valid);
    target
        .run_jj(["sync-current", &sync_destination(&build)])
        .success();
    assert_eq!(build.read_file(".gitmodules"), malformed.as_bytes());
    assert!(!build.root().join("child/file").exists());
    Ok(())
}

#[test]
fn test_bundle_sync_history_with_unavailable_module_pins() -> TestResult {
    use gix::object::tree::EntryKind;
    use testutils::git;

    let env = sync_environment();
    let upstream = env.env_root().join("module.git");
    let module = git::init_bare(&upstream);
    let branch = "refs/heads/main";
    let pin = git::add_commit(&module, branch, "file", b"cached pin", "module", &[]).commit_id;
    git::set_symbolic_reference(&module, "HEAD", branch);

    let history = git::init_bare(&env.env_root().join("owner.git"));
    let declaration = format!(
        "[submodule \"child\"]\npath = child\nurl = {}\n",
        upstream.display()
    );
    let empty = gix::ObjectId::empty_tree(history.object_hash());
    let mut tree = history.edit_tree(empty)?;
    tree.upsert(
        ".gitmodules",
        EntryKind::Blob,
        history.write_blob(declaration.repeat(2))?.detach(),
    )?;
    let missing_pin = history
        .write_blob(b"oid absent from module store")?
        .detach();
    tree.upsert("child", EntryKind::Commit, missing_pin)?;
    let missing = git::write_commit(&history, branch, tree.write()?.detach(), "missing pin", &[]);
    tree.upsert(
        ".gitmodules",
        EntryKind::Blob,
        history.write_blob(declaration)?.detach(),
    )?;
    tree.upsert("child", EntryKind::Commit, pin)?;
    let available = git::write_commit(
        &history,
        branch,
        tree.write()?.detach(),
        "available pin",
        &[missing],
    );
    git::write_commit(&history, branch, empty, "remove module", &[available]);
    git::set_symbolic_reference(&history, "HEAD", branch);

    env.run_jj_in(".", ["clone", "owner.git", "source"])
        .success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    let current = revision(&source, "@", "commit_id");
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", "all()"])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), current);
    assert!(!target.root().join("child").exists());
    for id in [missing, available] {
        assert_eq!(
            revision(&target, &id.to_string(), "commit_id"),
            id.to_string()
        );
    }
    target.run_jj(["new", &missing.to_string()]).success();
    assert!(!target.root().join("child/file").exists());
    let receiver_work = revision(&target, "@", "commit_id");

    source.run_jj(["new", &available.to_string()]).success();
    source.run_jj(["submodule", "load", "child"]).success();
    source.run_jj(["submodule", "unload", "child"]).success();
    drop(module);
    fs::remove_dir_all(&upstream)?;
    target
        .run_jj([
            "bundle",
            "sync-from",
            &sync_destination(&source),
            "-r",
            "all()",
            "--no-edit",
        ])
        .success();
    assert_eq!(revision(&target, "@", "commit_id"), receiver_work);
    target.run_jj(["new", &available.to_string()]).success();
    target.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(target.read_file("child/file"), "cached pin");

    // The receiver can still use its own copy when the sender loses its store.
    let path = source.root().join(".kk/repo");
    let settings = testutils::user_settings();
    let factories = jj_lib::default_backend_factories::default_backend_factories();
    let loader = factories.load_repo(&settings, &path)?;
    let registry = jj_lib::submodule::managed::ManagedModules::new(
        path,
        jj_lib::metadata::ROOT,
        loader.owner_metadata().unwrap().clone(),
    );
    let child = registry
        .find(jj_lib::metadata::ROOT, "child", upstream.to_str().unwrap())?
        .unwrap();
    let native = registry.git_store_path(child.id)?;
    let saved = env.env_root().join("saved-store");
    fs::rename(&native, &saved)?;
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", "all()"])
        .success();
    assert_eq!(target.read_file("child/file"), "cached pin");

    // A corrupt loose object at a requested pin must still surface a read error.
    fs::rename(&saved, &native)?;
    let hex = missing_pin.to_string();
    let store = registry.load_store(child.id, &settings)?;
    let git = jj_lib::git::get_git_backend(&store)?.git_repo_path();
    let dir = git.join("objects").join(&hex[..2]);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(&hex[2..]), b"corrupt object")?;
    let failed = source.run_jj([
        "bundle",
        "sync-to",
        &destination,
        "-r",
        "all()",
        "--no-edit",
    ]);
    assert!(!failed.status.success(), "{failed:?}");
    assert!(failed.stderr.raw().contains(&hex), "{failed:?}");
    Ok(())
}

#[test]
fn test_sync_current_reports_blocked_checkout() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    env.run_jj_in(".", ["init", "target"]).success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    let destination = sync_destination(&target);
    source.write_file("file", "incoming");
    target.write_file(".gitignore", "file\n");
    target.write_file("file", "existing ignored file");

    let failed = source.run_jj(["sync-current", &destination]);
    assert!(!failed.status.success());
    assert!(failed.stdout.raw().is_empty());
    assert!(failed.stderr.raw().contains("blocked by existing files"));
    assert_eq!(target.read_file("file"), "existing ignored file");

    target.remove_file("file");
    source.run_jj(["sync-current", &destination]).success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(target.read_file("file"), "incoming");
    Ok(())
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
    assert!(Pointer::parse(target.read_file("data.bin").as_slice()).is_some());
    target.run_jj(["lfs", "checkout", "data.bin"]).success();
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
fn test_bundle_sync_single_node_preserves_original_patch_on_relay() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("before", "same content\n");
    source.write_file("deleted", "old content\n");
    source.run_jj(["commit", "-m", "base"]).success();
    let parent = revision(&source, "@-", "commit_id");
    fs::rename(source.root().join("before"), source.root().join("after"))?;
    source.remove_file("deleted");
    source.write_file("added", "new content\n");
    source.run_jj(["describe", "-m", "tip"]).success();
    let id = revision(&source, "@", "commit_id");
    let args = ["show", "-T", "", "--git", &id];
    let expected = source.run_jj(args).success();
    assert!(expected.stdout.raw().contains("rename from before"));

    let first = env.work_dir("first");
    let destination = sync_destination(&first);
    source.run_jj(["bundle", "sync-to", &destination]).success();
    assert_eq!(
        first.run_jj(args).success().stdout.raw(),
        expected.stdout.raw()
    );
    assert_eq!(revision(&first, "@-", "commit_id"), "0".repeat(40));
    let git = testutils::git::open(first.git_dir());
    assert!(
        git.find_commit(gix::ObjectId::from_hex(parent.as_bytes())?)
            .is_err()
    );

    let second = env.work_dir("second");
    fs::create_dir(second.root())?;
    second
        .run_jj(["bundle", "sync-from", &destination])
        .success();
    second.run_jj(["util", "gc"]).success();
    assert_eq!(
        second.run_jj(args).success().stdout.raw(),
        expected.stdout.raw()
    );
    second
        .run_jj(["bundle", "sync-from", &destination])
        .success();
    assert!(fs::read(env.env_root().join("sync-bundle"))?.is_empty());
    Ok(())
}

#[test]
fn test_bundle_sync_existing_native_shallow_node_gets_original_patch() -> TestResult {
    let env = sync_environment();
    let upstream = testutils::git::init_bare(env.env_root().join("upstream"));
    let base = testutils::git::add_commit(
        &upstream,
        "refs/heads/master",
        "file",
        b"base\n",
        "base",
        &[],
    );
    let tip = testutils::git::add_commit(
        &upstream,
        "refs/heads/master",
        "file",
        b"tip\n",
        "tip",
        &[base.commit_id],
    )
    .commit_id
    .to_string();
    env.run_jj_in(".", ["clone", "--branch", "master", "upstream", "source"])
        .success();
    env.run_jj_in(
        ".",
        [
            "clone", "--depth", "1", "--branch", "master", "upstream", "target",
        ],
    )
    .success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    let absent = env.work_dir("absent");
    let failed = target.run_jj([
        "bundle",
        "sync-to",
        &sync_destination(&absent),
        "-r",
        &tip,
        "--no-edit",
    ]);
    assert!(!failed.status.success());
    assert!(
        failed
            .stderr
            .raw()
            .contains("Deepen the source history first")
    );
    assert!(!absent.root().exists());

    let expected = source.run_jj(["show", "-T", "", "--git", &tip]).success();
    let prior = target.run_jj(["show", "-T", "", "--git", &tip]).success();
    assert_ne!(prior.stdout.raw(), expected.stdout.raw());
    let operation = target.current_operation_id();
    source
        .run_jj([
            "bundle",
            "sync-to",
            &sync_destination(&target),
            "-r",
            &tip,
            "--no-edit",
        ])
        .success();
    assert_ne!(target.current_operation_id(), operation);
    assert_eq!(
        target
            .run_jj(["show", "-T", "", "--git", &tip])
            .success()
            .stdout
            .raw(),
        expected.stdout.raw(),
    );
    assert_eq!(
        revision(&target, &format!("{tip}-"), "commit_id"),
        "0".repeat(40)
    );
    Ok(())
}

#[test]
fn test_bundle_sync_rejects_merge_with_an_unknown_native_base() {
    let env = sync_environment();
    let upstream = testutils::git::init_bare(env.env_root().join("upstream"));
    let base =
        testutils::git::add_commit(&upstream, "refs/heads/base", "file", b"base\n", "base", &[]);
    let left = testutils::git::add_commit(
        &upstream,
        "refs/heads/left",
        "file",
        b"left\n",
        "left",
        &[base.commit_id],
    );
    let right = testutils::git::add_commit(
        &upstream,
        "refs/heads/right",
        "file",
        b"right\n",
        "right",
        &[base.commit_id],
    );
    let merge = testutils::git::add_commit(
        &upstream,
        "refs/heads/master",
        "file",
        b"resolved\n",
        "merge",
        &[left.commit_id, right.commit_id],
    )
    .commit_id
    .to_string();
    env.run_jj_in(
        ".",
        [
            "clone", "--depth", "2", "--branch", "master", "upstream", "source",
        ],
    )
    .success();
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    let failed = source.run_jj([
        "bundle",
        "sync-to",
        &sync_destination(&target),
        "-r",
        &merge,
        "--no-edit",
    ]);
    assert!(!failed.status.success(), "{failed}");
    assert!(
        failed
            .stderr
            .raw()
            .contains("Deepen the source history first"),
        "{failed}"
    );
    assert!(!target.root().exists());
}

#[test_case::test_case(false; "legacy")]
#[test_case::test_case(true; "owner")]
fn test_bundle_sync_exact_selection_deepen_and_v4_apply(owner: bool) -> TestResult {
    let env = sync_environment();
    let operation_id = |work: &TestWorkDir| {
        work.run_jj([
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n",
            "1",
            "-T",
            "id",
        ])
        .success()
        .stdout
        .raw()
        .to_owned()
    };
    if owner {
        env.add_config("git.write-change-id-header = false");
        for name in ["target", "applied", "interrupted", "checkpoint-only"] {
            let root = env.env_root().join(name);
            fs::create_dir_all(&root)?;
            pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
                &testutils::user_settings(),
                &root,
                jj_lib::ref_name::WorkspaceName::DEFAULT,
                gix::hash::Kind::Sha1,
                &jj_lib::default_backend_factories::default_backend_factories(),
            ))?;
        }
    } else {
        let root = env.env_root().join("target");
        fs::create_dir_all(&root)?;
        pollster::block_on(jj_lib::workspace::Workspace::init_internal_git(
            &testutils::user_settings(),
            &root,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
        ))?;
    }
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
    if owner {
        for name in ["interrupted", "checkpoint-only"] {
            let interrupted = env.work_dir(name);
            let repository = interrupted.root().join(".kk/repo");
            let backend_type = fs::read(repository.join("store/type"))?;
            {
                let settings = testutils::user_settings();
                let factories = jj_lib::default_backend_factories::default_backend_factories();
                let loader = factories.load_repo(&settings, &repository)?;
                let repo = pollster::block_on(loader.load_at_head(None))?;
                let options =
                    jj_lib::git::GitSettings::from_settings(&settings)?.to_subprocess_options();
                pollster::block_on(jj_lib::bundle::snapshot::stage(
                    &repo,
                    &env.env_root().join("snapshot.kkbundle"),
                    options,
                    None,
                ))?;
                if name == "checkpoint-only" {
                    let owner = loader.owner_metadata().unwrap();
                    let pending = owner.pending_preparation()?.unwrap();
                    let mut intent: serde_json::Value = serde_json::from_slice(&pending.intent)?;
                    intent["journal"]["fetch_request"] = serde_json::json!({"branches":null,"tags":null,"tracked":false,"remotes":null,
                            "all_remotes":false,"unshallow":false,"since":null,"snapshot":false,
                            "commits":[c],"depth":null});
                    owner.prepare_filesystem(&serde_json::to_vec(&intent)?)?;
                }
                // End the process before publication; only durable recovery data survives.
                loader.owner_metadata().unwrap().abort();
            }
            if name == "checkpoint-only" {
                fs::remove_file(repository.join(jj_lib::bundle::snapshot::JOURNAL))?;
                let database =
                    jj_lib::metadata::MetadataStore::load(&repository.join("metadata.db"), false)?;
                let generation = database.snapshot()?.generation();
                let failed = interrupted.run_jj(["fetch", "--depth", "2", "--remote", "elsewhere"]);
                assert_eq!(database.snapshot()?.generation(), generation, "{failed:?}");
                assert!(database.pending_preparation()?.is_some());
                assert!(
                    failed.stderr.raw().contains("Interrupted history import"),
                    "{failed:?}"
                );
                let blocked = interrupted.run_jj(["status"]);
                assert!(
                    blocked.stderr.raw().contains("Interrupted snapshot import"),
                    "{blocked:?}"
                );
                assert_eq!(database.snapshot()?.generation(), generation);
                assert!(database.pending_preparation()?.is_some());
            }
            if name == "checkpoint-only" {
                assert!(
                    !interrupted
                        .run_jj(["bundle", "apply", "../snapshot.kkbundle"])
                        .status
                        .success()
                );
                interrupted.run_jj(["fetch", "--commit", &c]).success();
            } else {
                interrupted
                    .run_jj(["bundle", "apply", "../snapshot.kkbundle"])
                    .success();
            }
            assert_eq!(revision(&interrupted, &c, "commit_id"), c);
            assert_eq!(
                revision(&interrupted, &c, "change_id"),
                revision(&source, &c, "change_id")
            );
            assert_eq!(
                revision(&interrupted, &format!("parents({c})"), "commit_id"),
                "0".repeat(40)
            );
            assert_eq!(fs::read(repository.join("store/type"))?, backend_type);
            assert!(!repository.join("shallow-state").exists());
            assert!(!repository.join(jj_lib::bundle::snapshot::JOURNAL).exists());
            let database =
                jj_lib::metadata::MetadataStore::load(&repository.join("metadata.db"), false)?;
            assert!(database.pending_preparation()?.is_none());
            assert!(
                database
                    .snapshot()?
                    .record(
                        jj_lib::metadata::ROOT,
                        jj_lib::metadata::ROOT,
                        "history",
                        b"state",
                    )?
                    .is_some()
            );
        }
    }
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
    let operation = operation_id(&target);
    source
        .run_jj(["bundle", "sync-to", &destination, "-r", &c, "--no-edit"])
        .success();
    assert!(captured_sync_bundle(&env).is_empty());
    assert_eq!(operation_id(&target), operation);
    assert_eq!(revision(&target, &format!("parents({c})"), "commit_id"), b);

    if !owner {
        env.run_jj_in(".", ["init", "applied"]).success();
    }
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
    let operation = operation_id(&applied);
    applied
        .run_jj(["bundle", "apply", "../snapshot.kkbundle"])
        .success();
    assert_eq!(operation_id(&applied), operation);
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
    assert_eq!(operation_id(&applied), operation);
    Ok(())
}

#[test_case::test_case(false, false, false; "absolute")]
#[test_case::test_case(true, false, false; "relative")]
#[test_case::test_case(false, true, false; "nested")]
#[test_case::test_case(false, false, true; "shared_source_placements")]
fn test_bundle_sync_owner_module_offline(
    relative: bool,
    nested: bool,
    aliases: bool,
) -> TestResult {
    use sha2::Digest as _;
    let env = sync_environment();
    env.add_config("git.write-change-id-header = false");
    let module_path = env.env_root().join("module.git");
    let module = testutils::git::init_bare(&module_path);
    let initial = testutils::git::add_commit(
        &module,
        "refs/heads/main",
        "file",
        b"original module contents\n",
        "initial",
        &[],
    )
    .commit_id;
    if nested {
        let declared = testutils::git::add_commit(
            &module,
            "refs/heads/main",
            ".gitmodules",
            format!(
                "[submodule \"nested\"]\npath = nested\nurl = {}\n",
                module_path.display()
            )
            .as_bytes(),
            "nested declaration",
            &[initial],
        )
        .commit_id;
        let mut tree = module.find_commit(declared)?.tree()?.edit()?;
        tree.upsert("nested", gix::object::tree::EntryKind::Commit, initial)?;
        let tree_id = tree.write()?.detach();
        testutils::git::write_commit(
            &module,
            "refs/heads/main",
            tree_id,
            "nested pin",
            &[declared],
        );
    }
    testutils::git::set_symbolic_reference(&module, "HEAD", "refs/heads/main");
    for name in ["source", "target", "recovery"] {
        let root = env.env_root().join(name);
        fs::create_dir_all(&root)?;
        pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
            &testutils::user_settings(),
            &root,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &jj_lib::default_backend_factories::default_backend_factories(),
        ))?;
    }
    let source = env.work_dir("source");
    let target = env.work_dir("target");
    source
        .run_jj(["submodule", "add", module_path.to_str().unwrap(), "child"])
        .success();
    if relative {
        source.write_file(
            ".gitmodules",
            "[submodule \"child\"]\npath = child\nurl = ../module.git\n",
        );
    }
    if nested {
        source
            .run_jj(["submodule", "load", "--recursive"])
            .success();
        source.write_file("child/nested/file", "unpushed nested contents\n");
    }
    source.write_file("child/file", "unpushed module contents\n");
    source.write_file("child/unchanged", "retained module blob\n");
    source.write_file("child/.gitattributes", "*.bin filter=lfs\n");
    let payload = "retained module LFS contents\n".repeat(1024);
    source.write_file("child/asset.bin", &payload);
    source.run_jj(["status"]).success();
    // Offline exports share the owner's gitlinks even with populated private module caches.
    source
        .run_jj(["bundle", "pack", "@", "../pins-only.kkbundle"])
        .success();
    let offline = fs::read(env.env_root().join("pins-only.kkbundle"))?;
    let size = u64::from_le_bytes(offline[8..16].try_into()?) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&offline[16..16 + size])?;
    assert!(manifest.get("modules").is_none());
    let pack_end =
        24 + size + u64::from_le_bytes(offline[16 + size..24 + size].try_into()?) as usize;
    assert_eq!(offline.len(), pack_end + 32);
    let selection = if aliases {
        pollster::block_on(async {
            use jj_lib::object_id::ObjectId as _;
            use jj_lib::repo::Repo as _;
            let settings = testutils::user_settings();
            let factories = jj_lib::default_backend_factories::default_backend_factories();
            let loader = factories.load_repo(&settings, &source.root().join(".kk/repo"))?;
            let repo = loader.load_at_head(None).await?;
            let current = repo
                .store()
                .get_commit_async(
                    repo.view()
                        .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
                        .unwrap(),
                )
                .await?;
            loader.owner_metadata().unwrap().begin()?;
            let old = jj_lib::repo_path::RepoPath::from_internal_string("child")?;
            let moved = jj_lib::repo_path::RepoPath::from_internal_string("moved")?;
            let modules = jj_lib::repo_path::RepoPath::from_internal_string(".gitmodules")?;
            let value = current.tree().path_value(old).await?;
            assert!(matches!(
                value.as_normal(),
                Some(jj_lib::backend::TreeValue::GitSubmodule(_))
            ));
            let text = format!(
                "[submodule \"child\"]\npath = moved\nurl = {}\n",
                module_path.display()
            );
            let file = testutils::write_file(repo.store(), modules, &text);
            let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
            tree.set_or_remove(old.to_owned(), None);
            tree.set_or_remove(moved.to_owned(), value.as_normal().cloned());
            tree.set_or_remove(
                modules.to_owned(),
                Some(jj_lib::backend::TreeValue::File {
                    id: file,
                    executable: false,
                    copy_id: jj_lib::backend::CopyId::placeholder(),
                }),
            );
            let mut tx = repo.start_transaction();
            let moved = tx
                .repo_mut()
                .new_commit(vec![current.id().clone()], tree.write_tree().await?)
                .write()
                .await?;
            let selection = format!("@ | {}", moved.id().hex());
            tx.commit("prepare shared module placement history").await?;
            loader.owner_metadata().unwrap().commit()?;
            TestResult::Ok(selection)
        })?
    } else {
        "@".to_owned()
    };
    let selected = revision(&source, "@", "commit_id");
    source
        .run_jj([
            "bundle",
            "sync-to",
            &sync_destination(&target),
            "--no-edit",
            "-r",
            &selection,
        ])
        .success();
    let bundle_path = env.env_root().join("module-snapshot.kkbundle");
    let first_bundle = captured_sync_bundle(&env);
    let length = u64::from_le_bytes(first_bundle[8..16].try_into().unwrap()) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&first_bundle[16..16 + length])?;
    let modules = manifest["modules"].as_array().unwrap();
    let commits: Vec<_> = modules
        .iter()
        .filter_map(|module| module["data"]["commits"].as_array())
        .flatten()
        .collect();
    assert!(!commits.is_empty());
    for commit in commits {
        assert!(
            !commit["patch"]["tree"]["trees"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    if aliases {
        assert_eq!(modules.len(), 2);
        assert_eq!(
            modules
                .iter()
                .filter(|module| module.get("data_source").is_some())
                .count(),
            1
        );
    }
    fs::write(&bundle_path, first_bundle)?;
    drop(module);
    fs::remove_dir_all(&module_path)?;
    target.run_jj(["edit", &selected]).success();
    target
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_eq!(target.read_file("child/file"), "unpushed module contents\n");
    assert!(Pointer::parse(target.read_file("child/asset.bin").as_slice()).is_some());
    target
        .run_jj(["lfs", "checkout", "child/asset.bin"])
        .success();
    assert_eq!(target.read_file("child/asset.bin"), payload);
    if nested {
        assert_eq!(
            target.read_file("child/nested/file"),
            "unpushed nested contents\n"
        );
    }
    assert!(!target.root().join("child/.kk").exists());
    assert!(!target.root().join("child/.git").exists());
    assert!(!target.root().join(".kk/repo/submodules/format").exists());
    target.run_jj(["status"]).success();
    assert_eq!(revision(&target, "@", "commit_id"), selected);
    let recovery = env.work_dir("recovery");
    let repository = recovery.root().join(".kk/repo");
    {
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader =
            factories.load_repo(&settings, &repository)?;
        let repo = pollster::block_on(loader.load_at_head(None))?;
        let options = jj_lib::git::GitSettings::from_settings(&settings)?.to_subprocess_options();
        pollster::block_on(jj_lib::bundle::snapshot::stage_in_workspace(
            &repo,
            &bundle_path,
            options,
            None,
            recovery.root(),
        ))?;
        loader.owner_metadata().unwrap().abort();
    }
    fs::remove_file(repository.join(jj_lib::bundle::snapshot::JOURNAL))?;
    recovery
        .run_jj(["bundle", "apply", bundle_path.to_str().unwrap()])
        .success();
    recovery.run_jj(["edit", &selected]).success();
    recovery
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_eq!(
        recovery.read_file("child/file"),
        "unpushed module contents\n"
    );
    assert!(Pointer::parse(recovery.read_file("child/asset.bin").as_slice()).is_some());
    recovery
        .run_jj(["lfs", "checkout", "child/asset.bin"])
        .success();
    assert_eq!(recovery.read_file("child/asset.bin"), payload);
    if nested {
        assert_eq!(
            recovery.read_file("child/nested/file"),
            "unpushed nested contents\n"
        );
    }
    source
        .run_jj(["bundle", "sync-to", &sync_destination(&target), "--no-edit"])
        .success();
    assert!(captured_sync_bundle(&env).is_empty());

    // Repair missing module LFS bytes without requiring missing commits or objects.
    let pointer = Pointer::parse(
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{:x}\nsize {}\n",
            sha2::Sha256::digest(payload.as_bytes()),
            payload.len(),
        )
        .as_bytes(),
    )
    .unwrap();
    let cached = {
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let repository = target.root().join(".kk/repo");
        let loader =
            factories.load_repo(&settings, &repository)?;
        let registry = jj_lib::submodule::managed::ManagedModules::new(
            repository,
            jj_lib::metadata::ROOT,
            loader.owner_metadata().unwrap().clone(),
        );
        let module = registry
            .find(
                jj_lib::metadata::ROOT,
                "child",
                module_path.to_str().unwrap(),
            )?
            .unwrap();
        let store = registry.load_store(module.id, &settings)?;
        jj_lib::lfs::Cache::from_backend(jj_lib::git::get_git_backend(&store)?)?
            .object_path(&pointer)
    };
    fs::remove_file(&cached)?;
    source
        .run_jj(["bundle", "sync-to", &sync_destination(&target), "--no-edit"])
        .success();
    assert_eq!(fs::read(&cached)?, payload.as_bytes());
    let bytes = captured_sync_bundle(&env);
    let length = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes[16..16 + length])?;
    assert_eq!(
        manifest["modules"][0]["data"]["payloads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A parent-only edit must carry no module sections or payloads.
    source.write_file("parent", "only parent changed\n");
    source
        .run_jj(["bundle", "sync-to", &sync_destination(&target), "--no-edit"])
        .success();
    let bytes = captured_sync_bundle(&env);
    let length = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes[16..16 + length])?;
    assert!(manifest.get("modules").is_none());

    // A subsequent child edit depends on objects retained from the first import.
    source.write_file("child/file", "incremental module contents\n");
    source.run_jj(["status"]).success();
    let next = revision(&source, "@", "commit_id");
    let shallow_before: Vec<_> = walkdir::WalkDir::new(target.root().join(".kk/repo"))
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|entry| entry.file_type().is_file() && entry.file_name() == "shallow")
        .map(|entry| Ok((entry.path().to_owned(), fs::read(entry.path())?)))
        .collect::<Result<_, std::io::Error>>()?;
    assert!(!shallow_before.is_empty());
    let blocked_ref = target
        .git_dir()
        .join("refs/jj/keep")
        .join(format!("{next}.lock"));
    fs::create_dir_all(&blocked_ref)?;
    let failed = source.run_jj(["bundle", "sync-to", &sync_destination(&target), "--no-edit"]);
    assert!(!failed.status.success(), "{failed:?}");
    for (path, original) in shallow_before {
        assert_eq!(
            fs::read(&path)?,
            original,
            "pre-checkpoint failure changed {}: {failed:?}",
            path.display()
        );
    }
    fs::remove_dir(&blocked_ref)?;
    source
        .run_jj(["bundle", "sync-to", &sync_destination(&target)])
        .success();
    assert_eq!(
        target.read_file("child/file"),
        "incremental module contents\n"
    );
    assert_eq!(
        target.read_file("child/unchanged"),
        "retained module blob\n"
    );
    source.write_file("child/file", "pulled module contents\n");
    assert_eq!(target.read_file("child/asset.bin"), payload);
    let bytes = captured_sync_bundle(&env);
    let length = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&bytes[16..16 + length])?;
    assert_eq!(
        manifest["modules"][0]["data"]["payloads"],
        serde_json::json!([])
    );
    let database =
        jj_lib::metadata::MetadataStore::load(&target.root().join(".kk/repo/metadata.db"), false)?;
    let generation = database.snapshot()?.generation();
    let truncated = target.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-from", &sync_destination(&source)])
            .env("KK_TEST_SYNC_TRUNCATE", "1")
    });
    assert!(!truncated.status.success());
    assert_eq!(database.snapshot()?.generation(), generation);
    assert!(database.pending_preparation()?.is_none());
    assert_eq!(
        target.read_file("child/file"),
        "incremental module contents\n"
    );
    target
        .run_jj(["bundle", "sync-from", &sync_destination(&source)])
        .success();
    assert_eq!(target.read_file("child/file"), "pulled module contents\n");
    let empty = env.work_dir("fresh");
    let lost = source.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-to", &sync_destination(&empty)])
            .env("KK_TEST_SYNC_DROP_ACK", "1")
    });
    assert!(!lost.status.success());
    assert!(
        lost.stderr
            .raw()
            .contains("remote may already have applied"),
        "{lost:?}"
    );
    empty.run_jj(["submodule", "load", "--recursive"]).success();
    assert_eq!(empty.read_file("child/file"), "pulled module contents\n");
    assert!(Pointer::parse(empty.read_file("child/asset.bin").as_slice()).is_some());
    empty
        .run_jj(["lfs", "checkout", "child/asset.bin"])
        .success();
    assert_eq!(empty.read_file("child/asset.bin"), payload);
    source
        .run_jj(["bundle", "sync-to", &sync_destination(&empty)])
        .success();
    assert!(captured_sync_bundle(&env).is_empty());
    Ok(())
}

#[test]
fn test_bundle_sync_retries_after_initiator_disconnects() -> TestResult {
    let env = sync_environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "source work");
    source.run_jj(["describe", "-m", "source"]).success();
    let head = revision(&source, "@", "commit_id");

    env.run_jj_in(".", ["init", "target"]).success();
    let target = env.work_dir("target");
    target.write_file("local", "target work");
    target.run_jj(["status"]).success();
    let operation = target.current_operation_id();

    let push = sync_destination(&target);
    let output = source.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-to", &push])
            .env("KK_TEST_SYNC_CLOSE_INPUT", "push")
            .timeout(std::time::Duration::from_secs(10))
    });
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("Truncated sync bundle"));
    assert_eq!(target.current_operation_id(), operation);
    target.run_jj(["status"]).success();

    let pull = sync_destination(&source);
    let output = target.run_jj_with(|cmd| {
        cmd.args(["bundle", "sync-from", &pull])
            .env("KK_TEST_SYNC_CLOSE_INPUT", "pull")
            .timeout(std::time::Duration::from_secs(10))
    });
    assert!(!output.status.success());
    assert_eq!(target.current_operation_id(), operation);
    source.run_jj(["status"]).success();

    target.run_jj(["bundle", "sync-from", &pull]).success();
    assert_eq!(revision(&target, "@", "commit_id"), head);
    source.run_jj(["bundle", "sync-to", &push]).success();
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
    assert_eq!(target.read_file("data.bin"), encoded.as_bytes());
    target.run_jj(["lfs", "checkout", "data.bin"]).success();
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
        .run_jj_with(|cmd| {
            cmd.args(["bundle", "sync-to", &destination, "--no-edit"])
                .env("KK_TEST_SYNC_READ_RECEIVER", target.root())
        })
        .success();
    // An ignored local file must not be overwritten or reported as fully synced.
    target.write_file(".gitignore", "file\n");
    target.write_file("file", "keep ignored contents");
    let failed = source.run_jj(["bundle", "sync-to", &destination]);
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
    target.write_file("file", "receiver edit");
    target.run_jj(["status"]).success();
    assert_eq!(revision(&target, "@-", "commit_id"), head);
    assert_eq!(target.read_file("file"), "receiver edit");
    target.run_jj(["undo"]).success();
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
    assert_eq!(&bytes[..8], b"KKBNDL\0\x04");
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
    assert_eq!(target.read_file("data.bin"), encoded.as_bytes());
    let fresh = env.work_dir("fresh");
    source
        .run_jj(["bundle", "sync-to", &sync_destination(&fresh)])
        .success();
    assert_eq!(
        revision(&fresh, "@", "commit_id"),
        revision(&source, "@", "commit_id")
    );
    assert_eq!(fresh.read_file("data.bin"), encoded.as_bytes());
    target.run_jj(["lfs", "checkout", "data.bin"]).success();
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
