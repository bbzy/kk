// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use testutils::TestResult;

use crate::common::TestEnvironment;

#[test_case::test_case("sha1")]
#[test_case::test_case("sha256")]
fn remote_build_without_git_or_rsync(object_hash: &str) -> TestResult {
    let mut env = TestEnvironment::default();
    let bin = env.env_root().join("transport-bin");
    fs::create_dir(&bin)?;
    fs::copy(assert_cmd::cargo::cargo_bin!("fake-ssh"), bin.join("ssh"))?;
    env.add_env_var("PATH", &bin);
    env.add_env_var("KK_TEST_RBUILD", "1");
    env.add_env_var("KK_TEST_SYNC_BINARY", assert_cmd::cargo::cargo_bin!("kk"));
    env.add_env_var("XDG_STATE_HOME", env.env_root().join("remote-state"));
    env.add_config("git.executable-path = '/nonexistent/kk-test-git'");
    env.run_jj_in(".", ["init", "--object-hash", object_hash, "source"]).success();
    let source = env.work_dir("source");
    source.write_file("input.txt", "source content\n");
    let remote = env.env_root().join("remote with spaces");
    let config = format!(
        "[defaults]\nhost='test-host'\nremote-dir={}\ncommand=\"/bin/sh -c 'printf artifact-contents > artifact.txt'\"\nartifacts=['artifact.txt']\noutput-dir='output'\npost-command=\"/bin/sh -c 'printf post-done > post.txt'\"\n",
        serde_json::to_string(&remote)?
    );
    source.write_file("remote-build.toml", config);
    let output = source.run_jj(["rbuild"]).success();
    let id = output
        .stdout
        .raw()
        .lines()
        .find_map(|line| line.strip_prefix("Job: "))
        .unwrap();
    assert_eq!(
        fs::read(source.root().join("output/artifact.txt"))?,
        b"artifact-contents"
    );
    assert_eq!(fs::read(source.root().join("post.txt"))?, b"post-done");
    fs::write(source.root().join("post.txt"), "user edit")?;
    source.run_jj(["rbuild", "fetch", id]).success();
    assert_eq!(fs::read(source.root().join("post.txt"))?, b"user edit");
    source.run_jj(["rbuild", "status", id]).success();
    source.run_jj(["rbuild", "logs", id]).success();
    source.write_file("input.txt", "updated source\n");
    source.run_jj(["rbuild"]).success();
    Ok(())
}
