// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::Read as _;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crate::common::TestEnvironment;

fn lfs_environment() -> TestEnvironment {
    let mut env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("file.bin", "test payload");
    work.run_jj(["status"]).success();
    let git = crate::common::test_binary!("fake-git");
    env.add_config(format!(
        "git.executable-path = {}",
        crate::common::to_toml_value(git.to_str().unwrap())
    ));
    env.add_env_var("KK_TEST_LFS_METER", env.env_root().to_owned());
    env
}

fn command(env: &TestEnvironment) -> Command {
    let template = env.new_jj_cmd();
    let mut cmd = Command::new(template.get_program());
    cmd.env_clear().current_dir(env.work_dir("repo").root());
    for (key, value) in template.get_envs() {
        if let Some(value) = value {
            cmd.env(key, value);
        }
    }
    cmd.env("TERM", "xterm-256color").stdout(Stdio::piped());
    cmd
}

#[test]
fn progress_while_waiting_for_working_copy_lock() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let path = work.root().join(".kk/working_copy/working_copy.lock");
    let lock = jj_lib::lock::FileLock::lock(path).unwrap();
    let mut child = command(&env)
        .arg("status")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(850));
    let blocked = child.try_wait().unwrap().is_none();
    drop(lock);
    let result = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(blocked && result.status.success(), "{stderr}");
    assert!(stderr.contains("Waiting for working copy lock"), "{stderr}");
}

#[test]
fn lfs_progress_before_exit() {
    let env = lfs_environment();
    let work = env.work_dir("repo");
    let op = work.current_operation_id();
    let mut child = command(&env)
        .args(["lfs", "fetch"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        use std::io::BufRead as _;
        for line in std::io::BufReader::new(stderr).lines() {
            sender.send(line.unwrap()).unwrap();
        }
    });
    let mut frames = Vec::new();
    while let Ok(line) = receiver.recv_timeout(Duration::from_secs(13)) {
        assert!(!line.contains('\x1b'));
        if line.contains("1/4 objects") {
            frames.push(line);
            if frames.len() == 2 {
                break;
            }
        }
    }
    let running = child.try_wait().unwrap().is_none();
    fs::write(env.env_root().join("resume"), []).unwrap();
    let output = child.wait_with_output().unwrap();
    reader.join().unwrap();
    assert!(running && output.status.success(), "{output:?}, {frames:?}");
    assert_eq!(frames.len(), 2);
    assert!(frames[0].contains("25%") && frames[0].contains("4 MB | 2 MB/s"));
    assert!(frames[1].contains("elapsed 10s") || frames[1].contains("elapsed 11s"));
    assert!(output.stdout.is_empty());
    assert_eq!(work.current_operation_id(), op);
    assert_eq!(work.read_file("file.bin"), "test payload");
}

#[test]
fn lfs_progress_flags_and_diagnostics() {
    let env = lfs_environment();
    let work = env.work_dir("repo");
    fs::write(env.env_root().join("resume"), []).unwrap();
    for option in [
        "--no-progress",
        "--config=ui.progress-indicator=false",
        "--quiet",
    ] {
        let out = work.run_jj(["lfs", "fetch", option]).success();
        assert_eq!(
            out.stderr.raw().contains("Materialized"),
            option != "--quiet",
            "{out}"
        );
        assert!(!out.stderr.raw().contains("Fetching"), "{out}");
        assert!(out.stdout.raw().is_empty());
    }
    fs::write(env.env_root().join("fail"), []).unwrap();
    for option in ["--no-progress", "--quiet", "--no-pager"] {
        let out = work.run_jj([option, "lfs", "fetch"]);
        assert!(!out.status.success(), "{out}");
        assert!(
            out.stderr
                .raw()
                .contains("transfer failed after first object"),
            "{out}"
        );
        assert!(!out.stderr.raw().contains("100%"), "{out}");
    }
}

#[test]
fn lfs_progress_terminal_and_interrupt() {
    use nix::sys::signal::Signal;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    let env = lfs_environment();
    let size = nix::pty::Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&size), None).unwrap();
    let mut child = command(&env)
        .args(["lfs", "fetch"])
        .stderr(Stdio::from(pty.slave))
        .spawn()
        .unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut stream = fs::File::from(pty.master);
        let mut bytes = Vec::new();
        let mut buf = [0; 512];
        let mut sent = false;
        while let Ok(n) = stream.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
            if !sent && String::from_utf8_lossy(&bytes).contains("1/4 objects") {
                sender.send(()).unwrap();
                sent = true;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let live = receiver.recv_timeout(Duration::from_secs(8)).is_ok();
    if live {
        kill(Pid::from_raw(child.id() as i32), Signal::SIGINT).unwrap();
    }
    let status = child.wait().unwrap();
    fs::write(env.env_root().join("resume"), []).unwrap();
    let log = reader.join().unwrap();
    assert!(live && !status.success(), "{log:?}");
    assert!(log.ends_with("\r\x1b[2K"), "{log:?}");
    assert!(!log.contains("\x1b[?25l"));
}

#[test]
#[ignore = "local performance comparison with 20,000 files"]
fn progress_large_working_copy() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    for dir in 0..100 {
        let root = work.root().join(dir.to_string());
        fs::create_dir(&root).unwrap();
        for file in 0..200 {
            fs::write(root.join(format!("{file}.txt")), "ordinary file").unwrap();
        }
    }
    work.write_file("test.bin", "payload");
    work.run_jj(["status"]).success();
    for args in [["lfs", "list"], ["util", "snapshot"]] {
        let mut times = [Vec::new(), Vec::new()];
        let mut baseline = None;
        for round in 0..8 {
            for mode in [round % 2, 1 - round % 2] {
                let mut cmd = command(&env);
                cmd.args(args);
                if mode == 0 {
                    cmd.arg("--no-progress");
                }
                let start = Instant::now();
                let result = cmd.output().unwrap();
                let ms = start.elapsed().as_micros() as f64 / 1000.0;
                assert!(result.status.success(), "{result:?}");
                assert_eq!(
                    &result.stdout,
                    baseline.get_or_insert_with(|| result.stdout.clone())
                );
                if round != 0 {
                    times[mode].push(ms);
                }
            }
        }
        for (mode, values) in times.iter_mut().enumerate() {
            println!("{args:?} progress={mode} times_ms={values:?}");
            values.sort_by(f64::total_cmp);
            println!("median_ms={}", values[values.len() / 2]);
        }
    }
}
