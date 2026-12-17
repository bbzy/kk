// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::Read as _;
use std::process::Child;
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
    let mut cmd = env.new_jj_process();
    cmd.current_dir(env.work_dir("repo").root());
    cmd.env("TERM", "xterm-256color").stdout(Stdio::piped());
    cmd
}

// Hold the lock until the child has actually printed the expected frame.
// Slow process startup on a busy builder should not shorten the lock wait.
fn output_while_locked(
    mut child: Child,
    terminal: Option<fs::File>,
    lock: jj_lib::lock::FileLock,
    expected: &'static str,
) -> String {
    let mut input: Box<dyn std::io::Read + Send> = match terminal {
        Some(file) => Box::new(file),
        None => Box::new(child.stderr.take().unwrap()),
    };
    let (ready, wait) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        let mut reported = false;
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                Err(err) if err.raw_os_error() == Some(libc::EIO) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => panic!("{err}"),
                Ok(n) => bytes.extend_from_slice(&buf[..n]),
            }
            if !reported && String::from_utf8_lossy(&bytes).contains(expected) {
                let _ = ready.send(());
                reported = true;
            }
        }
        String::from_utf8(bytes).unwrap()
    });
    let blocked =
        wait.recv_timeout(Duration::from_secs(10)).is_ok() && child.try_wait().unwrap().is_none();
    drop(lock);
    let result = child.wait_with_output().unwrap();
    let log = reader.join().unwrap();
    assert!(
        blocked && result.status.success(),
        "expected {expected}, got {log:?}"
    );
    log
}

#[test]
fn progress_while_waiting_for_working_copy_lock() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let path = work.root().join(".kk/working_copy/working_copy.lock");
    let lock = jj_lib::lock::FileLock::lock(path).unwrap();
    let child = command(&env)
        .arg("status")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    output_while_locked(child, None, lock, "Waiting for working copy lock");
}

#[test]
fn progress_fits_narrow_stderr_with_piped_stdout() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let lock = jj_lib::lock::FileLock::lock(work.root().join(".kk/working_copy/working_copy.lock"))
        .unwrap();
    let size = nix::pty::Winsize {
        ws_row: 24,
        ws_col: 24,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&size), None).unwrap();
    let child = command(&env)
        .env("COLUMNS", "100")
        .arg("status")
        .stderr(Stdio::from(pty.slave))
        .spawn()
        .unwrap();
    let log = output_while_locked(
        child,
        Some(fs::File::from(pty.master)),
        lock,
        "\x1b[2KWaiting",
    );
    let frames = log
        .split('\r')
        .filter_map(|s| s.strip_prefix("\x1b[2K"))
        .collect::<Vec<_>>();
    assert!(frames.iter().any(|s| s.starts_with("Waiting")), "{log:?}");
    assert!(frames.iter().all(|s| s.len() < 24), "{log:?}");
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
        assert!(out.stderr.raw().contains("remote missing object"), "{out}");
        if option != "--quiet" {
            assert!(
                out.stderr.raw().contains("remote: rejected by policy"),
                "{out}"
            );
            assert!(
                !out.stderr.raw().lines().any(|line| line.trim() == "git:"),
                "{out}"
            );
            assert!(
                out.stderr
                    .raw()
                    .contains("refs/heads/topic failed: access denied"),
                "{out}"
            );
        }
        assert!(!out.stderr.raw().contains("100%"), "{out}");
    }
}

fn terminal_log(cmd: &mut Command) -> String {
    let (status, log) = terminal_log_status(cmd);
    assert!(status.success(), "{log:?}");
    log
}

fn terminal_log_status(cmd: &mut Command) -> (std::process::ExitStatus, String) {
    let size = nix::pty::Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&size), None).unwrap();
    let mut child = cmd
        .env(
            "KK_TEST_TERMINAL",
            nix::unistd::ttyname(&pty.slave).unwrap(),
        )
        .stdout(Stdio::from(pty.slave.try_clone().unwrap()))
        .stderr(Stdio::from(pty.slave))
        .spawn()
        .unwrap();
    // The command keeps duplicated slave fds until it is dropped or reset.
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let reader = thread::spawn(move || {
        let mut stream = fs::File::from(pty.master);
        let mut bytes = Vec::new();
        // Linux reports EIO on the master after the last slave closes.
        if let Err(err) = stream.read_to_end(&mut bytes) {
            assert_eq!(err.raw_os_error(), Some(libc::EIO));
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let status = child.wait().unwrap();
    (status, reader.join().unwrap())
}

#[test]
fn progress_resumes_after_git_prompt() {
    let env = lfs_environment();
    fs::write(env.env_root().join("resume"), []).unwrap();
    let log = terminal_log(command(&env).args(["lfs", "fetch"]));
    assert!(log.contains("Git password: answered"), "{log:?}");
    assert!(!log.contains("Fetching reference"), "{log:?}");
    assert!(log.contains("1/4 objects"), "{log:?}");
}

#[test]
fn progress_respects_ssh_prompt() {
    let mut env = TestEnvironment::default();
    crate::test_bundle_command::configure_sync_transport(&mut env);
    env.add_env_var("KK_TEST_SSH_PROMPT", "1");
    env.add_env_var("KK_TEST_SYNC_PAUSE", "1");
    env.run_jj_in(".", ["init", "source"]).success();
    env.run_jj_in(".", ["init", "repo"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "source\n");
    source.run_jj(["status"]).success();
    let remote = format!("test-host:{}", source.root().display());
    let log = terminal_log(command(&env).args(["bundle", "sync-from", &remote]));
    assert!(log.contains("SSH passphrase: answered"), "{log:?}");
    assert!(log.contains("\x1b[2Kremote notice"), "{log:?}");
    assert!(log.contains("last SSH notice\r\n"), "{log:?}");

    source.write_file("second", "new data\n");
    source.run_jj(["status"]).success();
    let output = command(&env)
        .args(["bundle", "sync-from", &remote])
        .env("KK_TEST_SSH_TTY_ANSWER", "1")
        .output()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    assert!(log.contains("SSH passphrase: \n"), "{log}");
    assert!(log.contains("last SSH notice\n"), "{log}");
    assert!(
        log.lines()
            .any(|line| line.starts_with("[progress] Receiving bundle")),
        "{log}"
    );

    source.write_file("third", "late warning\n");
    source.run_jj(["status"]).success();
    let output = command(&env)
        .args(["bundle", "sync-from", &remote])
        .env_remove("KK_TEST_SSH_PROMPT")
        .env("KK_TEST_SSH_LATE_WARNING", "1")
        .output()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    let (_, log) = log.split_once("late SSH notice\n").expect(&log);
    assert!(
        log.lines()
            .any(|line| line.starts_with("[progress] Receiving bundle")),
        "{log}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn progress_drains_ssh_diagnostics_after_backpressure() {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;

    let mut env = TestEnvironment::default();
    crate::test_bundle_command::configure_sync_transport(&mut env);
    env.run_jj_in(".", ["init", "repo"]).success();
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    // SAFETY: the writer is open and F_GETPIPE_SZ takes no extra arguments.
    let capacity = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETPIPE_SZ) };
    assert!(capacity > 0);
    writer.write_all(&vec![b'.'; capacity as usize]).unwrap();
    let mut child = command(&env)
        .args(["bundle", "sync-from", "test-host:source"])
        .env("KK_TEST_SSH_FAILURE", "1")
        .stderr(writer)
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(1600));
    let mut log = String::new();
    reader.read_to_string(&mut log).unwrap();
    assert!(!child.wait().unwrap().success());
    let stderr = &log[capacity as usize..];
    assert!(stderr.contains("Connecting to peer\n"), "{stderr}");
    assert!(stderr.contains("Final SSH diagnostic\n"), "{stderr}");
}

#[test]
fn progress_while_waiting_for_passthrough_slot() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let repo = env.work_dir("repo");
    repo.write_file("a", "one");
    let slots = repo.root().join(".kk/run/default");
    fs::create_dir_all(&slots).unwrap();
    let lock = jj_lib::lock::FileLock::lock(slots.join("1.lock")).unwrap();
    let child = command(&env)
        .args([
            "run",
            "--passthrough",
            "--jobs",
            "1",
            "--ignore-changes",
            "-r",
            "@",
            "--",
        ])
        .arg(crate::common::test_binary!("fake-formatter"))
        .args(["--stderr", "fragment"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = output_while_locked(child, None, lock, "[progress] Running commands");
    assert!(
        !log.split_once("fragment").unwrap().1.contains("[progress]"),
        "{log}"
    );
}

#[test]
fn progress_resumes_at_checkout_after_passthrough() {
    let mut env = TestEnvironment::default();
    env.add_env_var("KK_TEST_FORMATTER_GATE", env.env_root().to_owned());
    env.run_jj_in(".", ["init", "repo"]).success();
    let repo = env.work_dir("repo");
    repo.write_file("a", "one");
    let mut child = command(&env)
        .args(["run", "--passthrough", "--jobs", "1", "-r", "@", "--"])
        .arg(crate::common::test_binary!("fake-formatter"))
        .args(["--stdout", "two", "--tee", "a"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Take the real working-copy lock after the initial snapshot, while
    // the child is working on its own checkout in the run slot.
    let slot = env.env_root().join("ready");
    let start = Instant::now();
    while !slot.exists()
        && child.try_wait().unwrap().is_none()
        && start.elapsed() < Duration::from_secs(8)
    {
        thread::sleep(Duration::from_millis(10));
    }
    let path = repo.root().join(".kk/working_copy/working_copy.lock");
    let lock = jj_lib::lock::FileLock::try_lock(path).unwrap();
    fs::write(env.env_root().join("resume"), []).unwrap();
    let log = output_while_locked(child, None, lock.unwrap(), "Waiting for working copy lock");
    let (_, tail) = log
        .split_once("Rewrote 1 commits.")
        .unwrap_or_else(|| panic!("{log}"));
    assert!(tail.contains("Waiting for working copy lock"), "{log}");
    assert_eq!(fs::read(repo.root().join("a")).unwrap(), b"onetwo");
}

#[test]
fn progress_preserves_partial_command_output() {
    let mut env = TestEnvironment::default();
    env.add_env_var("KK_TEST_SLOW_FORMATTER", "1");
    env.run_jj_in(".", ["init", "repo"]).success();
    let repo = env.work_dir("repo");
    repo.write_file("a", "one");
    repo.run_jj(["commit", "-m", "one"]).success();
    repo.write_file("a", "two");
    let helper = crate::common::test_binary!("fake-formatter");
    for stream in ["--stdout", "--stderr"] {
        let log = terminal_log(
            command(&env)
                .args(["run", "--ignore-changes", "--jobs", "1", "-r", "@-|@", "--"])
                .arg(&helper)
                .args([stream, "fragment"]),
        );
        assert!(log.contains("fragmentfragment"), "{log:?}");
    }
    let output = command(&env)
        .args(["run", "--ignore-changes", "--jobs", "1", "-r", "@-|@", "--"])
        .arg(&helper)
        .args(["--stderr", "fragment"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success() && stderr.contains("fragmentfragment"),
        "{stderr}"
    );
}

#[test]
fn progress_respects_merged_output_and_resumes_after_warning() {
    let mut env = TestEnvironment::default();
    env.add_env_var("KK_TEST_SLOW_FORMATTER", "after-tee");
    env.run_jj_in(".", ["init", "repo"]).success();
    let repo = env.work_dir("repo");
    repo.write_file("a", "one");
    repo.run_jj(["commit", "-m", "one"]).success();
    repo.write_file("a", "two");
    let helper = crate::common::test_binary!("fake-formatter");
    let path = env.env_root().join("combined.log");
    let combined = fs::File::create(&path).unwrap();
    let status = command(&env)
        .args(["run", "--ignore-changes", "--jobs", "1", "-r", "@-|@", "--"])
        .arg(&helper)
        .args(["--stdout", "fragment", "--tee"])
        .arg(env.env_root().join("first-output"))
        .stdout(combined.try_clone().unwrap())
        .stderr(combined)
        .status()
        .unwrap();
    let log = fs::read_to_string(path).unwrap();
    assert!(
        status.success() && log.contains("fragmentfragment"),
        "{log}"
    );

    let (status, log) = terminal_log_status(
        command(&env)
            .args(["run", "--keep-changes", "--jobs", "1", "-r", "@-|@", "--"])
            .arg(&helper)
            .args(["--stderr", "fragment", "--fail", "--tee"])
            .arg(env.env_root().join("first-error")),
    );
    assert!(!status.success(), "{log}");
    let (_, tail) = log
        .split_once("Failed revision:")
        .unwrap_or_else(|| panic!("{log}"));
    assert!(tail.contains("Running commands"), "{log}");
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
