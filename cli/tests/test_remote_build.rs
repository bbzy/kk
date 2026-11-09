// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use testutils::TestResult;

use crate::common::TestEnvironment;

fn environment() -> TestEnvironment {
    let mut env = TestEnvironment::default();
    let bin = env.env_root().join("transport-bin");
    fs::create_dir(&bin).unwrap();
    fs::copy(crate::common::test_binary!("fake-ssh"), bin.join("ssh")).unwrap();
    env.add_env_var("PATH", &bin);
    env.add_env_var("KK_TEST_RBUILD", "1");
    env.add_env_var("KK_TEST_SYNC_BINARY", crate::common::test_binary!("kk"));
    env.add_env_var("XDG_STATE_HOME", env.env_root().join("remote-state"));
    env
}

fn store(root: &Path) -> PathBuf {
    let pointer = root.join(".kk/repo");
    if pointer.is_file() {
        root.join(".kk")
            .join(fs::read_to_string(pointer).unwrap().trim())
            .canonicalize()
            .unwrap()
    } else {
        pointer.canonicalize().unwrap()
    }
}

fn configuration(remote: &Path) -> String {
    format!(
        "[defaults]\nhost='test-host'\nremote-dir={}\ncommand='true'\n",
        serde_json::to_string(remote).unwrap()
    )
}

#[test]
fn rpc_sessions_are_reused_for_polling_and_multiple_artifacts() -> TestResult {
    let mut env = environment();
    let connections = env.env_root().join("connections");
    env.add_env_var("KK_TEST_RBUILD_CONNECTIONS", &connections);
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("binary", b"\0\xff\n{\"result\":\"status\"}\n");
    source.write_file("empty", b"");
    // Copy tracked inputs into untracked artifact paths before archiving.
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}artifacts=['result-*']\noutput-dir='output'\n",
            configuration(&env.env_root().join("remote")).replace(
                "command='true'",
                "command='/bin/sleep 1; /bin/cp binary result-binary; /bin/cp empty result-empty'"
            )
        ),
    );
    let output = source.run_jj(["rbuild"]).success();
    let id = output
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    let sessions = fs::read_to_string(&connections)?;
    assert_eq!(
        sessions
            .lines()
            .filter(|line| *line == "rbuild --internal-rpc")
            .count(),
        2
    );
    assert_eq!(
        sessions
            .lines()
            .filter(|line| *line == "bundle sync-receive")
            .count(),
        1
    );
    assert_eq!(
        fs::read(source.root().join("output/result-binary"))?,
        fs::read(source.root().join("binary"))?
    );
    assert!(fs::read(source.root().join("output/result-empty"))?.is_empty());

    fs::write(&connections, "")?;
    source.run_jj(["rbuild", "logs", id]).success();
    assert_eq!(fs::read_to_string(&connections)?.lines().count(), 1);
    fs::write(&connections, "")?;
    source.run_jj(["rbuild", "fetch", id]).success();
    assert_eq!(fs::read_to_string(&connections)?.lines().count(), 1);
    Ok(())
}

#[test]
fn repeated_builds_keep_only_latest_artifacts_locally_and_remotely() -> TestResult {
    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("input", "first");
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}artifacts=['result']\n",
            configuration(&env.env_root().join("remote"))
                .replace("command='true'", "command='/bin/cp input result'")
        ),
    );
    let build = source.run_jj(["rbuild"]).success();
    let first = build
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap()
        .to_owned();
    source.write_file("input", "second");
    let build = source.run_jj(["rbuild"]).success();
    let second = build
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap()
        .to_owned();
    let output = source.root().join(".kk-rbuild/artifacts/default");
    assert_eq!(fs::read(output.join("result"))?, b"second");
    let remote_state = env.env_root().join("remote-state/kk/remote-build");
    assert_eq!(
        fs::read(remote_state.join("artifacts/source/default/result"))?,
        b"second"
    );
    for id in [&first, &second] {
        assert!(
            !source
                .root()
                .join(".kk-rbuild/jobs")
                .join(id)
                .join("received")
                .exists()
        );
        assert!(
            !remote_state
                .join("jobs")
                .join(id)
                .join("artifacts")
                .exists()
        );
    }
    assert!(output.is_dir());
    let old = source.run_jj(["rbuild", "fetch", &first]);
    assert!(!old.status.success());
    assert!(old.stderr.raw().contains("replaced by a newer build"));
    source.run_jj(["rbuild", "fetch", &second]).success();
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}artifacts=['result']\n",
            configuration(&env.env_root().join("remote"))
                .replace("command='true'", "command='exit 1'")
        ),
    );
    assert!(!source.run_jj(["rbuild"]).status.success());
    assert_eq!(fs::read(output.join("result"))?, b"second");
    assert_eq!(
        fs::read(remote_state.join("artifacts/source/default/result"))?,
        b"second"
    );
    Ok(())
}

#[test_case::test_case("", 1, false)]
#[test_case::test_case(
    "{\"operation\":\"status\",\"id\":\"JOB\"}\n{\"operation\":\"status\",\"id\":\"JOB\"}\n",
    3,
    false
)]
#[test_case::test_case("{\"operation\":\"status\",\"id\":\"JOB\"}\n{", 3, true)]
#[test_case::test_case(
    "{\"operation\":\"start\"}\n{\"operation\":\"status\",\"id\":\"JOB\"}\n",
    2,
    true
)]
fn rpc_session_eof_and_errors(input: &str, frames: usize, error: bool) -> TestResult {
    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(
        "kk-rbuild.toml",
        configuration(&env.env_root().join("remote")),
    );
    let build = source.run_jj(["rbuild"]).success();
    let id = build
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    let output = env
        .new_jj_cmd()
        .args(["rbuild", "--internal-rpc"])
        .write_stdin(input.replace("JOB", id))
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .success()
        .get_output()
        .clone();
    let responses: Vec<serde_json::Value> = String::from_utf8(output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(responses.len(), frames);
    assert_eq!(responses[0]["result"], "hello");
    assert_eq!(responses[0]["version"], 10);
    assert_eq!(responses.last().unwrap()["result"] == "error", error);
    Ok(())
}

#[test_case::test_case("7")]
#[test_case::test_case("9")]
fn old_rpc_protocol_is_rejected_before_submission(version: &str) -> TestResult {
    let mut env = environment();
    env.add_env_var("KK_TEST_RBUILD_OLD_PROTOCOL", version);
    let connections = env.env_root().join("connections");
    env.add_env_var("KK_TEST_RBUILD_CONNECTIONS", &connections);
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let remote = env.env_root().join("remote");
    source.write_file("kk-rbuild.toml", configuration(&remote));
    let output = source.run_jj(["rbuild"]);
    assert!(!output.status.success());
    assert!(
        output
            .stderr
            .raw()
            .contains("incompatible remote kk rbuild protocol")
    );
    assert!(!remote.exists());
    assert_eq!(fs::read_to_string(connections)?, "rbuild --internal-rpc\n");
    Ok(())
}

#[test_case::test_case("prepared")]
#[test_case::test_case("started")]
fn disconnect_preserves_submission_boundary(frame: &str) -> TestResult {
    let mut env = environment();
    let connections = env.env_root().join("connections");
    env.add_env_var("KK_TEST_RBUILD_CONNECTIONS", &connections);
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let remote = env.env_root().join("remote");
    source.write_file("input", "input");
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}artifacts=['result']\noutput-dir='output'\n",
            configuration(&remote).replace(
                "command='true'",
                "command='/bin/sleep 1; /bin/cp input result'"
            )
        ),
    );
    let output = env
        .new_jj_cmd()
        .current_dir(source.root())
        .env("KK_TEST_RBUILD_DISCONNECT_AFTER", frame)
        .arg("rbuild")
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .failure()
        .get_output()
        .clone();
    let stdout = String::from_utf8(output.stdout)?;
    let id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    assert_eq!(
        fs::read_to_string(&connections)?
            .lines()
            .filter(|line| *line == "rbuild --internal-rpc")
            .count(),
        1
    );
    if frame == "started" {
        source.run_jj(["rbuild", "logs", id]).success();
        source.run_jj(["rbuild", "fetch", id]).success();
        assert_eq!(fs::read(source.root().join("output/result"))?, b"input");
    } else {
        assert!(!source.run_jj(["rbuild", "logs", id]).status.success());
        assert!(!source.run_jj(["rbuild", "fetch", id]).status.success());
        assert!(!remote.join("kk-work/source/result").exists());
        assert!(!source.root().join("output").exists());
    }

    Ok(())
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn shared_storage_builds_coordinate_work_locks(same_work: bool) -> TestResult {
    let env = environment();
    let remote = env.env_root().join("remote");
    let first_marker = env.env_root().join("first-started");
    let second_marker = env.env_root().join("second-started");
    let release = env.env_root().join("release");
    for name in ["first", "second"] {
        env.run_jj_in(".", ["init", name]).success();
        let source = env.work_dir(name);
        source
            .run_jj(["remote", "add", "origin", "https://example.org/kk.git"])
            .success();
        let work = remote.join(if same_work { "shared" } else { name });
        source.write_file(
            "kk-rbuild.toml",
            format!(
                "{}remote-work-dir={}\n",
                configuration(&remote),
                serde_json::to_string(&work)?
            ),
        );
    }
    let mut first = env.new_jj_cmd();
    first
        .current_dir(env.env_root().join("first"))
        .timeout(std::time::Duration::from_secs(40))
        .args([
            "rbuild",
            "--command",
            "/bin/sh -c 'printf started > \"$MARKER\"; i=0; while ! test -f \"$RELEASE\"; do \
             i=$((i+1)); if test $i -ge 300; then exit 1; fi; /bin/sleep 0.1; done'",
        ])
        .arg("--env")
        .arg(format!("MARKER={}", first_marker.display()))
        .arg("--env")
        .arg(format!("RELEASE={}", release.display()));
    let first_thread = std::thread::spawn(move || first.output().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !first_marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !first_marker.exists() {
        fs::write(&release, "release")?;
        let output = first_thread.join().unwrap();
        panic!(
            "first build did not start: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut second = env.new_jj_cmd();
    second
        .current_dir(env.env_root().join("second"))
        .timeout(std::time::Duration::from_secs(40))
        .args([
            "rbuild",
            "--command",
            "/bin/sh -c 'printf started > \"$MARKER\"'",
        ])
        .arg("--env")
        .arg(format!("MARKER={}", second_marker.display()));
    let second_thread = std::thread::spawn(move || second.output().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut observed = false;
    while std::time::Instant::now() < deadline {
        observed = if same_work {
            fs::read_dir(env.env_root().join("remote-state/kk/remote-build/jobs"))?
                .filter_map(Result::ok)
                .any(|entry| {
                    fs::read_to_string(entry.path().join("build.log"))
                        .unwrap_or_default()
                        .contains("Waiting for remote work lock")
                })
        } else {
            second_marker.exists()
        };
        if observed {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let second_started_before_release = second_marker.exists();
    fs::write(&release, "release")?;
    let first_result = first_thread.join().unwrap();
    let second_result = second_thread.join().unwrap();
    assert!(
        first_result.status.success(),
        "{}",
        String::from_utf8_lossy(&first_result.stderr)
    );
    assert!(
        second_result.status.success(),
        "{}",
        String::from_utf8_lossy(&second_result.stderr)
    );
    assert!(
        observed,
        "expected lock wait or parallel build was not observed"
    );
    assert_eq!(second_started_before_release, !same_work);
    Ok(())
}

#[test]
fn environment_extensions_reach_remote_worker_and_survive_fetch() -> TestResult {
    let mut env = environment();
    env.add_env_var("KK_TEST_EXTENDED", "inherited");
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let remote = env.env_root().join("remote");
    let config = format!(
        r#"[defaults]
host = 'test-host'
remote-dir = {}
command = '''/bin/sh -c 'printf "%s" "$KK_TEST_EXTENDED" > artifact.txt' '''
artifacts = ['artifact.txt']
output-dir = 'output'
[defaults.env]
KK_TEST_EXTENDED = {{ prepend = ['before'], append = ['after'] }}
"#,
        serde_json::to_string(&remote)?
    );
    source.write_file("kk-rbuild.toml", config);
    let output = source.run_jj(["rbuild"]).success();
    let artifact = source.root().join("output/artifact.txt");
    assert_eq!(fs::read_to_string(&artifact)?, "before:inherited:after");
    let id = output
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    source.run_jj(["rbuild", "fetch", id]).success();
    assert_eq!(fs::read_to_string(&artifact)?, "before:inherited:after");
    Ok(())
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn cli_build_files_and_environment_work_without_config(explicit: bool) -> TestResult {
    let mut env = environment();
    env.add_env_var("KK_TEST_EXTENDED", "inherited");
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitignore", "scripts/\n.kk-rbuild/\n");
    source.write_file("input", "tracked");
    source.write_file(".kk-rbuild/kk-rbuild.toml", "invalid TOML [");
    source.write_file(
        "scripts/build.sh",
        "printf '%s' \"$KK_TEST_EXTENDED\" > artifact.txt\n/bin/cat input >> artifact.txt\n",
    );
    let remote = env.env_root().join("remote");
    let remote_arg = remote.to_str().unwrap();
    let mut args = vec!["rbuild"];
    if explicit {
        args.push("build");
    }

    args.extend([
        "--no-config",
        "--host",
        "test-host",
        "--host",
        "unused-host",
        "--remote-dir",
        remote_arg,
        "--command",
        "/bin/sh scripts/build.sh",
        "--build-files",
        "scripts",
        "--artifacts",
        "artifact.txt",
        "--output-dir",
        "output",
        "--env-extend",
        "KK_TEST_EXTENDED={prepend=['before'],append=['after'],separator='|'}",
    ]);
    let output = source.run_jj(args).success();
    let artifact = source.root().join("output/artifact.txt");
    assert_eq!(
        fs::read_to_string(&artifact)?,
        "before|inherited|aftertracked"
    );
    assert!(!remote.join("kk-work/source/scripts/build.sh").exists());
    let files = source.run_jj(["file", "list"]).success();
    assert!(!files.stdout.raw().contains("scripts/build.sh"));
    let id = output
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    source.run_jj(["rbuild", "fetch", id]).success();
    assert_eq!(
        fs::read_to_string(&artifact)?,
        "before|inherited|aftertracked"
    );
    Ok(())
}

#[test]
fn cli_build_files_override_nested_configuration_base() -> TestResult {
    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitignore", "scripts/\n.kk-rbuild/\n");
    source.write_file("scripts/build.sh", "printf invocation > artifact.txt\n");
    let remote = env.env_root().join("remote");
    source.write_file(
        ".kk-rbuild/kk-rbuild.toml",
        format!("{}build-files=['missing.sh']\n", configuration(&remote)),
    );
    source
        .run_jj([
            "rbuild",
            "--build-files",
            "scripts",
            "--command",
            "/bin/sh scripts/build.sh",
            "--artifacts",
            "artifact.txt",
            "--output-dir",
            "output",
        ])
        .success();
    assert_eq!(
        fs::read_to_string(source.root().join("output/artifact.txt"))?,
        "invocation"
    );
    assert!(!remote.join("kk-work/source/scripts/build.sh").exists());
    Ok(())
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn ignored_build_files_follow_toml_directory_and_are_cleaned(nested: bool) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(".gitignore", "scripts/\n.kk-rbuild/\n");
    source.write_file("project/input", "tracked source");
    let config_dir = if nested {
        source.root().join(".kk-rbuild")
    } else {
        source.root().to_owned()
    };
    fs::create_dir_all(config_dir.join("scripts"))?;
    let script = config_dir.join("scripts/build.sh");
    fs::write(&script, "#!/bin/sh\n/bin/cat ../scripts/data > out.txt\n")?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let remote = env.env_root().join("remote");
    fs::write(
        config_dir.join("kk-rbuild.toml"),
        format!(
            r#"[defaults]
host = 'test-host'
remote-dir = {}
build-dir = 'project'
build-files = ['scripts']
command = '../scripts/build.sh'
artifacts = ['out.txt']
output-dir = 'output'
"#,
            serde_json::to_string(&remote)?
        ),
    )?;
    for (content, uploads) in [
        ("first build", 2),
        ("first build", 0),
        ("updated script data", 1),
    ] {
        fs::write(config_dir.join("scripts/data"), content)?;
        let result = source.run_jj(["rbuild"]).success();
        assert!(
            result
                .stderr
                .raw()
                .contains(&format!("Uploading {uploads} of 2 build files"))
        );
        assert_eq!(
            fs::read_to_string(source.root().join("output/out.txt"))?,
            content
        );
        let work = remote.join("kk-work/source");
        assert!(!work.join("scripts/build.sh").exists());
        assert!(!work.join("scripts/data").exists());
        let files = source.run_jj(["file", "list"]).success();
        assert!(!files.stdout.raw().contains("scripts/build.sh"));
    }
    fs::write(&script, "#!/bin/sh\nexit 7\n")?;
    let failure = source.run_jj(["rbuild"]);
    assert!(!failure.status.success());
    assert!(!remote.join("kk-work/source/scripts/build.sh").exists());
    assert!(!remote.join("kk-work/source/scripts/data").exists());
    Ok(())
}

#[test]
fn incompatible_existing_storage_is_rejected() -> TestResult {
    let env = environment();
    env.run_jj_in(".", ["init", "--object-hash", "sha256", "source"])
        .success();
    env.run_jj_in(".", ["init", "--object-hash", "sha1", "pool"])
        .success();
    let source = env.work_dir("source");
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}remote-repo-dir={}\n",
            configuration(&env.env_root().join("remote")),
            serde_json::to_string(&env.env_root().join("pool"))?
        ),
    );
    let output = source.run_jj(["rbuild"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("object format mismatch"));
    env.run_jj_in("pool", ["status"]).success();
    Ok(())
}

#[test]
fn formal_submodules_keep_parent_storage_with_exact_pool_override() -> TestResult {
    let mut env = environment();
    let child = testutils::git::init_bare(env.env_root().join("child.git"));
    testutils::git::add_commit(
        &child,
        "refs/heads/main",
        "file",
        b"child contents",
        "child",
        &[],
    );
    testutils::git::set_symbolic_reference(&child, "HEAD", "refs/heads/main");
    // The fixture needs Git while adding its local submodule, before transport isolation.
    env.add_env_var("PATH", std::env::var_os("PATH").unwrap_or_default());
    env.run_jj_in(".", ["init", "source"]).success();
    env.run_jj_in(
        "source",
        ["submodule", "add", child.path().to_str().unwrap(), "child"],
    )
    .success();
    env.add_env_var("PATH", env.env_root().join("transport-bin"));
    let source = env.work_dir("source");
    let remote = env.env_root().join("remote");
    let pool = remote.join("exact-repo");
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}remote-repo-dir={}\n",
            configuration(&remote),
            serde_json::to_string(&pool)?
        ),
    );
    // An unrelated fixture inside a loaded submodule is not a build input.
    fs::create_dir_all(source.root().join("child/fixture/.kk"))?;
    source.run_jj(["rbuild"]).success();
    assert!(pool.join(".kk/repo").is_dir());
    let work = remote.join("kk-work/source");
    assert_eq!(fs::read(work.join("child/file"))?, b"child contents");
    let native = env.work_dir(work.join("child")).git_dir().canonicalize()?;
    assert!(native.starts_with(store(&pool)));
    assert!(!work.join("child/.kk").exists());
    assert!(!work.join("child/.git").exists());
    source.run_jj(["rbuild"]).success();
    assert_eq!(
        env.work_dir(work.join("child")).git_dir().canonicalize()?,
        native
    );
    source.write_file("child/file", "unpublished child contents");
    source.run_jj(["rbuild"]).success();
    assert_eq!(
        fs::read(work.join("child/file"))?,
        b"unpublished child contents"
    );
    // An unloaded source module must not survive from the previous build.
    source.run_jj(["submodule", "unload", "child"]).success();
    source.run_jj(["rbuild"]).success();
    assert!(!work.join("child/file").exists());
    assert!(native.is_dir());
    source.run_jj(["submodule", "load", "child"]).success();
    source.run_jj(["rbuild"]).success();
    assert_eq!(
        fs::read(work.join("child/file"))?,
        b"unpublished child contents"
    );
    Ok(())
}

#[test_case::test_case(false; "cached ancestor")]
#[test_case::test_case(true; "missing ancestor cache")]
fn managed_nested_build_selection_is_exact_and_offline(remove_cache: bool) -> TestResult {
    let mut env = environment();
    let child = testutils::git::init_bare(env.env_root().join("child.git"));
    let leaf = testutils::git::add_commit(
        &child,
        "refs/heads/main",
        "file",
        b"leaf contents",
        "leaf",
        &[],
    )
    .commit_id;
    let declared = testutils::git::add_commit(
        &child,
        "refs/heads/main",
        ".gitmodules",
        format!(
            "[submodule \"nested\"]\npath=nested\nurl={}\n",
            child.path().display()
        )
        .as_bytes(),
        "nested declaration",
        &[leaf],
    )
    .commit_id;
    let mut tree = child.find_commit(declared)?.tree()?.edit()?;
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, leaf)?;
    let tree_id = tree.write()?.detach();
    testutils::git::write_commit(&child, "refs/heads/main", tree_id, "nested", &[declared]);
    testutils::git::set_symbolic_reference(&child, "HEAD", "refs/heads/main");
    env.add_env_var("PATH", std::env::var_os("PATH").unwrap_or_default());
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source
        .run_jj(["submodule", "add", child.path().to_str().unwrap(), "child"])
        .success();
    let remote = env.env_root().join("remote");
    source.write_file("kk-rbuild.toml", configuration(&remote));
    // A real source workspace with a different loaded selection shares native stores.
    source.run_jj(["new"]).success();
    source
        .run_jj(["workspace", "add", "-r", "@-", "../sibling"])
        .success();
    let sibling = env.work_dir("sibling");
    sibling.run_jj(["submodule", "load", "child"]).success();
    source
        .run_jj(["submodule", "load", "--recursive", "child"])
        .success();
    source.write_file("child/nested/file", "unpublished nested contents");
    source.run_jj(["status"]).success();
    // All later transports and checkouts must use the owner bundle, without Git or origin.
    fs::rename(child.path(), env.env_root().join("origin-offline"))?;
    drop(source);
    drop(sibling);
    env.add_env_var("PATH", env.env_root().join("transport-bin"));
    let source = env.work_dir("source");
    let sibling = env.work_dir("sibling");
    source.run_jj(["rbuild"]).success();
    let work = remote.join("kk-work/source");
    assert_eq!(
        fs::read(work.join("child/nested/file"))?,
        b"unpublished nested contents"
    );
    assert!(!work.join("child/.kk").exists());
    assert!(!work.join("child/nested/.kk").exists());
    sibling.run_jj(["rbuild"]).success();
    assert_eq!(fs::read(work.join("child/file"))?, b"leaf contents");
    assert!(!work.join("child/nested/file").exists());
    source.run_jj(["rbuild"]).success();
    assert_eq!(
        fs::read(work.join("child/nested/file"))?,
        b"unpublished nested contents"
    );
    // The remote caches an entire subtree, then restores its ancestor at a pin
    // which no longer declares that descendant. Its unpublished files survive.
    let (_, remote_child) = env.work_dir(work.join("child")).managed_module().unwrap();
    source.run_jj(["submodule", "unload", "child"]).success();
    source.run_jj(["rbuild"]).success();
    if remove_cache {
        fs::remove_dir_all(
            work.join(".kk/managed-cache/unloaded")
                .join(jj_lib::hex_util::encode_hex(&remote_child)),
        )?;
    }
    sibling
        .run_jj([
            "submodule",
            "load",
            "child",
            "--revision",
            &leaf.to_string(),
        ])
        .success();
    sibling.run_jj(["rbuild"]).success();
    assert_eq!(fs::read(work.join("child/file"))?, b"leaf contents");
    assert!(!work.join("child/nested/file").exists());
    source.run_jj(["submodule", "load", "child"]).success();
    source.run_jj(["rbuild"]).success();
    assert_eq!(
        fs::read(work.join("child/nested/file"))?,
        b"unpublished nested contents"
    );
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}artifacts=['child/nested/file']\n",
            configuration(&remote)
        ),
    );
    let blocked = source.run_jj(["rbuild"]);
    assert!(!blocked.status.success(), "{blocked}");
    assert!(
        blocked
            .stderr
            .raw()
            .contains("artifact rule matches tracked source"),
        "{blocked}"
    );
    assert_eq!(
        fs::read(work.join("child/nested/file"))?,
        b"unpublished nested contents"
    );
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}build-files=['child/nested/file']\n",
            configuration(&remote)
        ),
    );
    let blocked = source.run_jj(["rbuild"]);
    assert!(!blocked.status.success(), "{blocked}");
    assert!(blocked.stderr.raw().contains("build-files"), "{blocked}");
    assert_eq!(
        fs::read(work.join("child/nested/file"))?,
        b"unpublished nested contents"
    );
    Ok(())
}

#[test_case::test_case(false; "same placement")]
#[test_case::test_case(true; "swapped ancestors")]
fn managed_build_replaces_nested_source_and_restores_its_cache(swap: bool) -> TestResult {
    let mut env = environment();
    let first = testutils::git::init_bare(env.env_root().join("first.git"));
    let a = testutils::git::add_commit(&first, "refs/heads/main", "file", b"first", "first", &[])
        .commit_id;
    testutils::git::set_symbolic_reference(&first, "HEAD", "refs/heads/main");
    let second = testutils::git::init_bare(env.env_root().join("second.git"));
    let b =
        testutils::git::add_commit(&second, "refs/heads/main", "file", b"second", "second", &[])
            .commit_id;
    testutils::git::set_symbolic_reference(&second, "HEAD", "refs/heads/main");
    let child = testutils::git::init_bare(env.env_root().join("child.git"));
    let declaration = testutils::git::add_commit(
        &child,
        "refs/heads/main",
        ".gitmodules",
        format!(
            "[submodule \"first\"]\npath=nested\nurl={}\n",
            first.path().display()
        )
        .as_bytes(),
        "declaration",
        &[],
    )
    .commit_id;
    let mut tree = child.find_commit(declaration)?.tree()?.edit()?;
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, a)?;
    let tree_id = tree.write()?.detach();
    let original = testutils::git::write_commit(
        &child,
        "refs/heads/main",
        tree_id,
        "first source",
        &[declaration],
    );
    let changed = child
        .write_blob(
            format!(
                "[submodule \"second\"]\npath=nested\nurl={}\n",
                second.path().display()
            )
            .as_bytes(),
        )?
        .detach();
    tree.upsert(".gitmodules", gix::object::tree::EntryKind::Blob, changed)?;
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, b)?;
    let tree_id = tree.write()?.detach();
    let replacement = testutils::git::write_commit(
        &child,
        "refs/heads/other",
        tree_id,
        "second source",
        &[original],
    );
    testutils::git::set_symbolic_reference(&child, "HEAD", "refs/heads/main");

    env.add_env_var("PATH", std::env::var_os("PATH").unwrap_or_default());
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source
        .run_jj(["submodule", "add", child.path().to_str().unwrap(), "child"])
        .success();
    if swap {
        source
            .run_jj(["submodule", "add", child.path().to_str().unwrap(), "other"])
            .success();
    }
    let remote = env.env_root().join("remote");
    source.write_file("kk-rbuild.toml", configuration(&remote));
    source.run_jj(["new"]).success();
    source
        .run_jj(["workspace", "add", "-r", "@-", "../sibling"])
        .success();
    let sibling = env.work_dir("sibling");
    if swap {
        let head = sibling
            .run_jj(["log", "--no-graph", "-r", "@", "-T", "commit_id"])
            .success();
        let head = gix::ObjectId::from_hex(head.stdout.raw().trim().as_bytes())?;
        let git = gix::open(sibling.git_dir())?;
        let declaration = testutils::git::add_commit(
            &git, "refs/heads/swapped", ".gitmodules",
            format!("[submodule \"child\"]\npath=other\nurl={}\n[submodule \"other\"]\npath=child\nurl={}\n", child.path().display(), child.path().display()).as_bytes(),
            "swap ancestors", &[head],
        ).commit_id;
        let mut tree = git.find_commit(declaration)?.tree()?.edit()?;
        tree.upsert("other", gix::object::tree::EntryKind::Commit, replacement)?;
        let tree_id = tree.write()?.detach();
        let target = testutils::git::write_commit(
            &git,
            "refs/heads/swapped",
            tree_id,
            "replace nested source while swapping",
            &[declaration],
        );
        sibling.seed_git_fixture_refs();
        sibling.run_jj(["new", &target.to_string()]).success();
        sibling
            .run_jj(["submodule", "load", "--recursive"])
            .success();
    } else {
        sibling
            .run_jj([
                "submodule",
                "load",
                "child",
                "--revision",
                "other",
                "--recursive",
            ])
            .success();
    }
    source
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    source.write_file("child/nested/file", "unpublished first");
    let replacement_path = if swap { "other/nested" } else { "child/nested" };
    sibling.write_file(format!("{replacement_path}/file"), "unpublished second");
    for origin in [&first, &second, &child] {
        let old = origin.path();
        fs::rename(old, old.with_extension("offline"))?;
    }
    drop(source);
    drop(sibling);
    env.add_env_var("PATH", env.env_root().join("transport-bin"));
    let source = env.work_dir("source");
    let sibling = env.work_dir("sibling");
    let work = remote.join("kk-work/source");
    source.run_jj(["rbuild"]).success();
    let (_, first_id) = env
        .work_dir(work.join("child/nested"))
        .managed_module()
        .unwrap();
    let first_native = env
        .work_dir(work.join("child/nested"))
        .git_dir()
        .canonicalize()?;
    for cached in [false, true] {
        if cached {
            source.run_jj(["submodule", "unload", "child"]).success();
            source.run_jj(["rbuild"]).success();
        }
        sibling.run_jj(["rbuild"]).success();
        let (_, second_id) = env
            .work_dir(work.join(replacement_path))
            .managed_module()
            .unwrap();
        assert_ne!(second_id, first_id);
        assert_eq!(
            fs::read(work.join(replacement_path).join("file"))?,
            b"unpublished second"
        );
        assert_eq!(
            fs::read(
                work.join(".kk/managed-cache/unloaded")
                    .join(jj_lib::hex_util::encode_hex(&first_id))
                    .join("file")
            )?,
            b"unpublished first"
        );
        assert!(first_native.is_dir());
        if cached {
            source.run_jj(["submodule", "load", "child"]).success();
        }
        source.run_jj(["rbuild"]).success();
        let (_, restored) = env
            .work_dir(work.join("child/nested"))
            .managed_module()
            .unwrap();
        assert_eq!(restored, first_id);
        assert_eq!(
            fs::read(work.join("child/nested/file"))?,
            b"unpublished first"
        );
        assert_eq!(
            env.work_dir(work.join("child/nested"))
                .git_dir()
                .canonicalize()?,
            first_native
        );
    }
    Ok(())
}

#[test]
fn url_names_share_storage_across_workspaces() -> TestResult {
    let env = environment();
    let remote = env.env_root().join("remote");
    for (index, url) in [
        "git@example.org:team/kk.git",
        "https://example.org/team/kk.git",
        "ssh://git@other.org/fork/kk.git",
    ]
    .iter()
    .enumerate()
    {
        let name = format!("input-{index}");
        env.run_jj_in(".", ["init", &name]).success();
        let source = env.work_dir(&name);
        source.run_jj(["remote", "add", "origin", url]).success();
        source.write_file("input.txt", format!("input {index}"));
        source.write_file(
            "kk-rbuild.toml",
            format!(
                "{}remote-work-dir={}\n",
                configuration(&remote),
                serde_json::to_string(&remote.join(format!("build-{index}")))?
            ),
        );
        source.run_jj(["rbuild"]).success();
        assert_eq!(
            store(&remote.join(format!("build-{index}"))),
            store(&remote.join("kk-repo/kk"))
        );
        assert_eq!(
            fs::read_to_string(remote.join(format!("build-{index}/input.txt")))?,
            format!("input {index}")
        );
    }
    assert_eq!(fs::read_dir(remote.join("kk-repo"))?.count(), 1);
    Ok(())
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn existing_work_storage_is_reused_and_edits_are_saved(attached: bool) -> TestResult {
    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    env.run_jj_in(".", ["init", "owner"]).success();
    let work = if attached {
        env.run_jj_in("owner", ["workspace", "add", "../existing"])
            .success();
        env.env_root().join("existing")
    } else {
        env.env_root().join("owner")
    };
    fs::write(work.join("saved.txt"), "local edits to preserve")?;
    fs::write(work.join(".gitignore"), "cache/\n")?;
    fs::create_dir(work.join("cache"))?;
    fs::write(work.join("cache/retained"), "cached")?;
    let source = env.work_dir("source");
    source.write_file("input.txt", "new input");
    source.write_file(".gitignore", "cache/\n");
    let blocked = env.env_root().join("not-a-directory");
    fs::write(&blocked, "must not be accessed as a repo")?;
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}remote-repo-dir={}\nremote-work-dir={}\n",
            configuration(&env.env_root().join("unused")),
            serde_json::to_string(&blocked.join("repo"))?,
            serde_json::to_string(&work)?
        ),
    );
    source.run_jj(["rbuild"]).success();
    assert_eq!(store(&work), store(&env.env_root().join("owner")));
    assert_eq!(fs::read_to_string(work.join("input.txt"))?, "new input");
    assert_eq!(fs::read_to_string(work.join("cache/retained"))?, "cached");
    let output = env
        .run_jj_in(
            &work,
            [
                "log",
                "--no-graph",
                "-r",
                "all()",
                "-T",
                "commit_id ++ '\n'",
            ],
        )
        .success();
    let saved = output.stdout.raw().lines().any(|id| {
        let output = env.run_jj_in(&work, ["file", "show", "-r", id, "saved.txt"]);
        output.status.success() && output.stdout.raw().contains("local edits to preserve")
    });
    assert!(saved);
    assert!(!env.env_root().join("unused").exists());
    Ok(())
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn multiple_repositories_use_flat_pools_and_relative_work_paths(overrides: bool) -> TestResult {
    let env = environment();
    fs::create_dir_all(env.env_root().join("inputs/nested"))?;
    env.run_jj_in("inputs", ["init", "alpha"]).success();
    env.run_jj_in("inputs", ["init", "nested/beta"]).success();
    let source = env.work_dir("inputs");
    let remote = env.env_root().join("remote");
    let pool = if overrides {
        remote.join("custom-repos")
    } else {
        remote.join("kk-repo")
    };
    let work = if overrides {
        remote.join("custom-work")
    } else {
        remote.join("kk-work")
    };
    let mut config = configuration(&remote);
    if overrides {
        config.push_str(&format!(
            "remote-repo-dir={}\nremote-work-dir={}\n",
            serde_json::to_string(&pool)?,
            serde_json::to_string(&work)?
        ));
    }
    source.write_file("kk-rbuild.toml", config);
    source.run_jj(["rbuild"]).success();
    assert_eq!(store(&work.join("alpha")), store(&pool.join("alpha")));
    assert_eq!(store(&work.join("nested/beta")), store(&pool.join("beta")));
    assert_eq!(fs::read_dir(&pool)?.count(), 2);
    Ok(())
}

#[test]
fn exact_pool_override_and_invalid_work_are_respected() -> TestResult {
    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    let pool = env.env_root().join("exact-repo");
    let work = env.env_root().join("exact-work");
    source.write_file(
        "kk-rbuild.toml",
        format!(
            "{}remote-repo-dir={}\nremote-work-dir={}\n",
            configuration(&env.env_root().join("unused")),
            serde_json::to_string(&pool)?,
            serde_json::to_string(&work)?
        ),
    );
    fs::create_dir(&work)?;
    fs::write(work.join("precious"), "untouched")?;
    let output = source.run_jj(["rbuild"]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(work.join("precious"))?, "untouched");
    assert!(!pool.exists());
    fs::remove_file(work.join("precious"))?;
    source.run_jj(["rbuild"]).success();
    assert_eq!(store(&pool), store(&work));
    assert!(pool.join(".kk/repo").is_dir());
    assert!(!pool.join("source").exists());
    Ok(())
}

#[test_case::test_case("sha1", true)]
#[test_case::test_case("sha256", true)]
#[test_case::test_case("sha1", false)]
fn remote_build_without_git_or_rsync(object_hash: &str, explicit_remote_dir: bool) -> TestResult {
    let mut env = TestEnvironment::default();
    let bin = env.env_root().join("transport-bin");
    fs::create_dir(&bin)?;
    fs::copy(crate::common::test_binary!("fake-ssh"), bin.join("ssh"))?;
    env.add_env_var("PATH", &bin);
    env.add_env_var("KK_TEST_RBUILD", "1");
    env.add_env_var("KK_TEST_SYNC_BINARY", crate::common::test_binary!("kk"));
    env.add_env_var("XDG_STATE_HOME", env.env_root().join("remote-state"));
    let temporary = env.env_root().join("system temporary");
    fs::create_dir(&temporary)?;
    env.add_env_var("TMPDIR", &temporary);
    let agent_temporary = env.env_root().join("agent-temporary");
    let agent_workspace = env.env_root().join("agent-workspace");
    env.add_env_var("TEMP_DIR", &agent_temporary);
    env.add_env_var("WORKSPACE_DIR", &agent_workspace);
    env.add_config("git.executable-path = '/nonexistent/kk-test-git'");
    env.run_jj_in(".", ["init", "--object-hash", object_hash, "source"])
        .success();
    let source = env.work_dir("source");
    source.write_file("input.txt", "source content\n");
    source.write_file(".gitattributes", "*.bin filter=lfs\n");
    source.write_file("data.bin", b"remote build payload\0\xff");
    let remote = env.env_root().join("remote with spaces");
    let remote_setting = if explicit_remote_dir {
        format!("remote-dir={}\n", serde_json::to_string(&remote)?)
    } else {
        String::new()
    };
    let config = format!(
        "[defaults]\nhost=['test-host', 'unused-host']\n{remote_setting}command=\"/bin/sh -c \
         'printf artifact-contents > \
         artifact.txt'\"\nartifacts=['artifact.txt']\noutput-dir='output'\npost-command=\"/bin/sh \
         -c 'printf post-done > post.txt'\"\n",
    );
    source.write_file("kk-rbuild.toml", &config);
    let output = source.run_jj(["rbuild"]).success();
    let storage = if explicit_remote_dir {
        &remote
    } else {
        &temporary
    };
    assert!(storage.join("kk-repo/source/.kk/repo").is_dir());
    assert!(storage.join("kk-work/source/.kk/repo").is_file());
    assert_eq!(
        fs::read(storage.join("kk-work/source/data.bin"))?,
        b"remote build payload\0\xff"
    );
    assert!(!agent_temporary.exists());
    assert!(!agent_workspace.exists());
    let id = output
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    assert!(
        env.env_root()
            .join("remote-state/kk/remote-build/jobs")
            .join(id)
            .join("job.json")
            .is_file()
    );
    assert_eq!(
        fs::read(source.root().join("output/artifact.txt"))?,
        b"artifact-contents"
    );
    assert_eq!(fs::read(source.root().join("post.txt"))?, b"post-done");
    fs::write(source.root().join("post.txt"), "user edit")?;
    let job: serde_json::Value = serde_json::from_slice(&fs::read(
        source
            .root()
            .join(".kk-rbuild/jobs")
            .join(id)
            .join("job.json"),
    )?)?;
    assert_eq!(job["config"]["host"], "test-host");
    assert_eq!(
        job["config"]["hosts"],
        serde_json::json!(["test-host", "unused-host"])
    );
    source.write_file(
        "kk-rbuild.toml",
        config.replace(
            "['test-host', 'unused-host']",
            "['unused-host', 'test-host']",
        ),
    );
    source.run_jj(["rbuild", "fetch", id]).success();
    assert_eq!(fs::read(source.root().join("post.txt"))?, b"user edit");
    source.run_jj(["rbuild", "status", id]).success();
    source.run_jj(["rbuild", "logs", id]).success();
    source.write_file("input.txt", "updated source\n");
    source.run_jj(["rbuild", "--host", "test-host"]).success();
    Ok(())
}

#[test]
fn concurrent_submission_waits_for_maintenance_lock() -> TestResult {
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    let env = environment();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file(
        "kk-rbuild.toml",
        configuration(&env.env_root().join("remote")),
    );
    let lock = fs::File::open(store(source.root()).join("maintenance.lock"))?;
    lock.lock()?;
    let isolated = env.new_jj_cmd();
    let mut command = std::process::Command::new(isolated.get_program());
    command.env_clear();
    for (key, value) in isolated.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    let log = env.env_root().join("submission.log");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;

        command.process_group(0);
    }
    let mut child = command
        .current_dir(source.root())
        .arg("rbuild")
        .stderr(fs::File::create(&log)?)
        .stdout(Stdio::null())
        .spawn()?;
    let terminate = |child: &mut std::process::Child| -> TestResult {
        #[cfg(unix)]
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(child.id().try_into()?),
            nix::sys::signal::Signal::SIGKILL,
        )?;
        #[cfg(not(unix))]
        child.kill()?;
        child.wait()?;
        Ok(())
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if fs::read_to_string(&log)?.contains("Waiting for repository maintenance lock:") {
            break;
        }
        if let Some(status) = child.try_wait()? {
            panic!(
                "submission exited before waiting: {status}: {}",
                fs::read_to_string(&log)?
            );
        }
        if Instant::now() >= deadline {
            terminate(&mut child)?;
            panic!("submission did not wait: {}", fs::read_to_string(&log)?);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    lock.unlock()?;
    loop {
        if let Some(status) = child.try_wait()? {
            assert!(status.success(), "{}", fs::read_to_string(&log)?);
            break;
        }
        if Instant::now() >= deadline {
            terminate(&mut child)?;
            panic!("submission did not complete: {}", fs::read_to_string(&log)?);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
