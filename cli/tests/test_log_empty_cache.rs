// Copyright 2026 The Jujutsu Authors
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
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use jj_lib::backend::ChangeId;
use jj_lib::object_id::ObjectId as _;
use test_case::test_case;

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

fn prepare_merge(test_env: &TestEnvironment, extra: bool) {
    // Fixture setup must not prewarm the result through operation summaries.
    test_env.add_config("templates.commit_summary = 'description'");
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work = test_env.work_dir("repo");
    work.run_jj(["new", "root()", "-m", "left"]).success();
    work.write_file("a", "left");
    let left = work
        .run_jj(["log", "-r", "@", "-G", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    work.run_jj(["new", "root()", "-m", "right"]).success();
    work.write_file("b", "right");
    let right = work
        .run_jj(["log", "-r", "@", "-G", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    work.run_jj(["new", &left, &right, "-m", "merge"]).success();
    if extra {
        work.write_file("c", "extra");
        work.run_jj(["log", "-r", "@", "-T", "commit_id", "-G"])
            .success();
    }
}

fn block_worker(root: &Path) -> fs::File {
    let directory = root.join(".kk/repo/empty-cache");
    fs::create_dir_all(&directory).unwrap();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("worker.lock"))
        .unwrap();
    lock.lock().unwrap();
    lock
}

fn wait_for_status(work: &TestWorkDir<'_>, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let output = work.run_jj([
            "log",
            "--ignore-working-copy",
            "-r",
            "@",
            "-G",
            "-T",
            "empty_status",
        ]);
        let output = output.success();
        if output.stdout.raw() == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "background calculation did not finish: {output}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test_case(false; "empty")]
#[test_case(true; "nonempty")]
fn test_log_empty_cache_calculates_after_foreground_exit(extra: bool) {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, extra);
    let work = test_env.work_dir("repo");
    let heads = || {
        use jj_lib::metadata::{MetadataStore, ROOT};
        let metadata =
            MetadataStore::load(&work.root().join(".kk/repo/metadata.db"), false).unwrap();
        metadata
            .snapshot()
            .unwrap()
            .record_keys(ROOT, ROOT, "op-heads", b"")
            .unwrap()
    };
    let before = heads();
    let lock = block_worker(work.root());
    let output = work.run_jj(["log", "-r", "@", "-G"]);
    let output = output.success();
    assert!(output.stdout.raw().contains("(calculating)"), "{output}");
    assert!(!output.stdout.raw().contains("(empty)"), "{output}");
    work.run_jj(["log", "-r", "@", "-G"]).success();
    let pending = work.root().join(".kk/repo/empty-cache/pending");
    assert_eq!(fs::read_dir(pending).unwrap().count(), 1);
    drop(lock);

    wait_for_status(&work, if extra { "nonempty" } else { "empty" });
    let output = work.run_jj(["log", "-r", "@", "-G"]);
    let output = output.success();
    assert!(!output.stdout.raw().contains("(calculating)"), "{output}");
    assert_eq!(output.stdout.raw().contains("(empty)"), !extra, "{output}");
    assert_eq!(heads(), before);
}

#[test]
fn test_log_empty_cache_worker_uses_effective_command_configuration() {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, false);
    let work = test_env.work_dir("repo");
    work.run_jj(["log", "-r", "@", "-G", "-T", "empty"])
        .success();
    let lock = block_worker(work.root());
    let output = work
        .run_jj(["log", "--config=merge.same-change=keep", "-r", "@", "-G"])
        .success();
    assert!(output.stdout.raw().contains("(calculating)"), "{output}");
    drop(lock);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let output = work
            .run_jj([
                "log",
                "--config=merge.same-change=keep",
                "-r",
                "@",
                "-G",
                "-T",
                "empty_status",
            ])
            .success();
        if output.stdout.raw() == "empty" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker lost the command's merge options: {output}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test_case(false; "empty")]
#[test_case(true; "nonempty")]
fn test_log_empty_cache_uses_changed_path_index(extra: bool) {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, extra);
    let work = test_env.work_dir("repo");
    work.run_jj(["debug", "index-changed-paths"]).success();
    let cache = work.root().join(".kk/repo/empty-cache");
    assert!(!cache.exists());

    let output = work
        .run_jj(["log", "-r", "@", "-G", "-T", "empty"])
        .success();
    assert_eq!(output.stdout.raw(), if extra { "false" } else { "true" });
    assert!(!cache.exists());

    let output = work
        .run_jj(["log", "-r", "@", "-G", "-T", "empty_status"])
        .success();
    assert_eq!(
        output.stdout.raw(),
        if extra { "nonempty" } else { "empty" }
    );
    let output = work.run_jj(["log", "-r", "@", "-G"]).success();
    assert!(!output.stdout.raw().contains("(calculating)"), "{output}");
    assert_eq!(output.stdout.raw().contains("(empty)"), !extra, "{output}");
    assert!(!cache.exists());
}

#[test_case(false; "empty")]
#[test_case(true; "nonempty")]
fn test_log_empty_cache_preserves_exact_queries(extra: bool) {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, extra);
    let work = test_env.work_dir("repo");
    let _lock = block_worker(work.root());
    let output = work.run_jj(["log", "-r", "@", "-G", "-T", "empty"]);
    let output = output.success();
    assert_eq!(output.stdout.raw(), if extra { "false" } else { "true" });
    let output = work.run_jj(["log", "-r", "@ & empty()", "-G", "-T", "description"]);
    let output = output.success();
    assert_eq!(output.stdout.raw(), if extra { "" } else { "merge\n" });
}

#[test]
fn test_log_empty_cache_reuses_metadata_and_invalidates_content() {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, false);
    let work = test_env.work_dir("repo");
    work.run_jj(["log", "-r", "@", "-G", "-T", "empty"])
        .success();
    let _lock = block_worker(work.root());
    work.run_jj(["describe", "-m", "renamed merge"]).success();
    let output = work.run_jj(["log", "-r", "@", "-G"]).success();
    assert!(output.stdout.raw().contains("(empty)"), "{output}");
    assert!(!output.stdout.raw().contains("(calculating)"), "{output}");

    work.write_file("c", "extra");
    let output = work.run_jj(["log", "-r", "@", "-G"]);
    let output = output.success();
    assert!(output.stdout.raw().contains("(calculating)"), "{output}");
    assert!(!output.stdout.raw().contains("(empty)"), "{output}");
    let output = work.run_jj(["log", "-r", "@", "-G", "-T", "empty"]);
    let output = output.success();
    assert_eq!(output.stdout.raw(), "false");
}

#[test]
fn test_log_empty_cache_recovers_a_claimed_request() {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, false);
    let work = test_env.work_dir("repo");
    let lock = block_worker(work.root());
    work.run_jj(["log", "-r", "@", "-G"]).success();
    let cache = work.root().join(".kk/repo/empty-cache");
    let pending = fs::read_dir(cache.join("pending"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // This is the durable state left by a worker that died after claiming work.
    fs::rename(pending, cache.join("active.json")).unwrap();
    drop(lock);
    wait_for_status(&work, "empty");
}

#[test]
fn test_log_empty_cache_progresses_while_output_is_blocked() {
    let test_env = TestEnvironment::default();
    prepare_merge(&test_env, false);
    let work = test_env.work_dir("repo");
    let id = work
        .run_jj(["log", "-r", "@", "-G", "-T", "change_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let id = ChangeId::try_from_reverse_hex(id).unwrap().hex();
    let environment = test_env.new_jj_cmd();
    let mut command = Command::new(environment.get_program());
    command.env_clear().current_dir(work.root());
    for (name, value) in environment.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    let mut child = command
        .args([
            "log",
            "-r",
            "@",
            "-G",
            "-T",
            "format_empty_commit_marker(self) ++ pad_end(200000, 'x')",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let cache = work.root().join(".kk/repo/empty-cache");
        let ready = fs::read_dir(&cache)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|entry| {
                let path = entry.path().join(&id[..2]);
                fs::read(path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .is_some_and(|value| {
                        value["entries"].as_object().is_some_and(|entries| {
                            entries.iter().any(|(key, value)| {
                                key.starts_with(&id) && value.as_bool() == Some(true)
                            })
                        })
                    })
            });
        if ready {
            break;
        }
        if Instant::now() >= deadline {
            drop(child.kill());
            let output = child.wait_with_output().unwrap();
            panic!(
                "calculation waited for the foreground pipe: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
    // No output has been read, so the foreground must still be blocked.
    assert!(child.try_wait().unwrap().is_none());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.len() >= 200000);
}
