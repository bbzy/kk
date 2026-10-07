use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use crate::common::TestEnvironment;

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

#[test]
fn history_and_quit_work_with_immediate_delayed_or_missing_background_reply() {
    for delay in [Some(Duration::ZERO), Some(Duration::from_millis(200)), None] {
        let env = TestEnvironment::default();
        env.run_jj_in(".", ["init", "repo"]).success();
        let work = env.work_dir("repo");
        if delay.is_none() {
            for title in [
                "FIRST_PAGE_ANCESTOR",
                "SECOND_PAGE_MARKER",
                "STARTUP_HISTORY",
            ] {
                work.run_jj(["new", "-m", title]).success();
            }
        } else {
            work.run_jj(["describe", "-m", "STARTUP_HISTORY"]).success();
        }
        work.write_file("file [at startup].txt", "YYYYYYYY\n");
        let configuration = env.env_root().join("jjui");
        std::fs::create_dir(&configuration).unwrap();
        let mut config =
            String::from("[askpass]\nenabled = false\n[revisions]\nlog_batch_size = 1\n");
        if let Some(delay) = delay {
            config.push_str("[preview]\nshow_at_start = true\n");
            if !delay.is_zero() {
                config.push_str("revision_command = ['custom-preview', '$change_id']\n");
            }
        }
        std::fs::write(configuration.join("config.toml"), config).unwrap();
        env.add_config(
            r#"
            aliases.custom-preview = ["show", "-T", "'CUSTOM_PREVIEW\\n'", "--no-patch", "-r"]
            [[--scope]]
            --when.commands = ["show"]
            --when.environments = ["KKUI=1"]
            templates.show = '"NATIVE_PREVIEW\n"'
            ui.diff-formatter = ":summary"
            [[--scope]]
            --when.commands = ["evolog"]
            --when.environments = ["KKUI=1"]
            templates.evolog = '"ZZZZZZZZ\n"'
            ui.diff-formatter = ":summary"
            [[--scope]]
            --when.commands = ["diff"]
            --when.environments = ["KKUI=1"]
            ui.diff-formatter = ":git"
            [[--scope]]
            --when.commands = ["operation show"]
            --when.environments = ["KKUI=1"]
            templates.op_show = '"QQQQQQQQ\n"'
            [[--scope]]
            --when.commands = ["config list"]
            --when.environments = ["KKUI=1"]
            revsets.log = "all()"
            templates.log = 'if(description.first_line() == "SECOND_PAGE_MARKER", "SECOND_PAGE_MARKER", if(empty, "PENDING", "UPDATED")) ++ "\n"'
        "#,
        );
        let (mut child, mut master, slave, original) =
            start_terminal(&env, work.root(), &configuration);
        let started = Instant::now();
        let mut output = Vec::new();
        let mut queried = None;
        let mut replied = false;
        let mut opened_description = false;
        let mut closed_description = None;
        let mut next_page = false;
        // Use distinct runs of letters: a differential terminal redraw may skip
        // identical cells shared by the old and new preview titles.
        let mut transitions = [
            ("NATIVE_PREVIEW", false, b"o"),
            ("QQQQQQQQ", true, b"v"),
            ("ZZZZZZZZ", true, b"l"),
        ]
        .into_iter()
        .peekable();
        let mut quit = false;
        let status = loop {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "TUI hung: {}",
                String::from_utf8_lossy(&output)
            );
            let mut descriptor = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Keep draining output during exit so PTY backpressure cannot stall restoration.
            if unsafe { libc::poll(&raw mut descriptor, 1, 10) } > 0 {
                let mut bytes = [0; 8192];
                if let Ok(count) = master.read(&mut bytes) {
                    output.extend_from_slice(&bytes[..count]);
                }
            }
            let text = String::from_utf8_lossy(&output);
            if queried.is_none() && text.contains("\x1b]11;?") {
                queried = Some(Instant::now());
            }
            if !replied
                && let (Some(delay), Some(queried)) = (delay, queried)
                && queried.elapsed() >= delay
            {
                master.write_all(b"\x1b]11;rgb:ffff/ffff/ffff\x07").unwrap();
                replied = true;
            }
            if delay.is_none() && !opened_description && text.contains("UPDATED") {
                master.write_all(b"\r").unwrap();
                opened_description = true;
            }
            if opened_description
                && closed_description.is_none()
                && text.contains("STARTUP_HISTORY")
            {
                master.write_all(b"\x1b").unwrap();
                closed_description = Some(Instant::now());
            }
            let ready = if delay.is_none() {
                if !next_page
                    && closed_description
                        .is_some_and(|time| time.elapsed() >= Duration::from_millis(150))
                {
                    master.write_all(b"j").unwrap();
                    next_page = true;
                }
                next_page && text.contains("SECOND_PAGE_MARKER")
            } else {
                replied
                    && text.contains(if delay == Some(Duration::ZERO) {
                        "NATIVE_PREVIEW"
                    } else {
                        "CUSTOM_PREVIEW"
                    })
            };
            if ready
                && delay == Some(Duration::ZERO)
                && let Some(&(marker, close_view, key)) = transitions.peek()
                && text.contains(marker)
            {
                if close_view {
                    master.write_all(b"\x1b").unwrap();
                    std::thread::sleep(Duration::from_millis(150));
                }
                master.write_all(key).unwrap();
                transitions.next();
            }
            if !quit
                && text.contains("UPDATED")
                && ready
                && (delay != Some(Duration::ZERO)
                    || (transitions.peek().is_none() && text.contains("YYYYYYYY")))
            {
                if delay == Some(Duration::ZERO) {
                    master.write_all(b"\x1b").unwrap();
                    std::thread::sleep(Duration::from_millis(150));
                }
                master.write_all(b"q").unwrap();
                quit = true;
            }
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
        };
        assert!(status.success(), "{}", String::from_utf8_lossy(&output));
        assert!(quit, "history was not displayed");
        assert!(String::from_utf8_lossy(&output).contains("\x1b[?1049l"));
        assert_eq!(nix::sys::termios::tcgetattr(&slave).unwrap(), original);
        let recorded = work
            .run_jj([
                "--ignore-working-copy",
                "file",
                "show",
                r#"file:"file [at startup].txt""#,
            ])
            .success();
        assert_eq!(recorded.stdout.raw(), "YYYYYYYY\n");
    }
}

fn start_terminal(
    env: &TestEnvironment,
    root: &std::path::Path,
    configuration: &std::path::Path,
) -> (Running, File, File, nix::sys::termios::Termios) {
    start_terminal_with(env, root, configuration, 24, &[])
}

fn start_terminal_with(
    env: &TestEnvironment,
    root: &std::path::Path,
    configuration: &std::path::Path,
    height: u16,
    args: &[&str],
) -> (Running, File, File, nix::sys::termios::Termios) {
    let size = nix::pty::Winsize {
        ws_row: height,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&size), None).unwrap();
    let master = File::from(pty.master);
    let slave = File::from(pty.slave);
    let original = nix::sys::termios::tcgetattr(&master).unwrap();
    let environment = env.new_jj_cmd();
    let mut command = Command::new(environment.get_program());
    command.env_clear().current_dir(root).args(args);
    for (name, value) in environment.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command
        .env("TERM", "xterm-256color")
        .env("KKUI_CONFIG_DIR", configuration)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // Give this child its own controlling terminal; no real terminal is changed.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY.into(), 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = Running(command.spawn().unwrap());
    (child, master, slave, original)
}

fn wait_for(master: &mut File, marker: &str) {
    let start = Instant::now();
    let mut output = Vec::new();
    loop {
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut fd, 1, 20) } > 0 {
            let mut buf = [0; 8192];
            let count = master.read(&mut buf).unwrap();
            output.extend_from_slice(&buf[..count]);
            if String::from_utf8_lossy(&output).contains(marker) {
                return;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "waiting for {marker}: {}",
            String::from_utf8_lossy(&output)
        );
    }
}

#[test]
fn inline_save_and_concurrent_description_edit() {
    for concurrent in [false, true] {
        let env = TestEnvironment::default();
        env.run_jj_in(".", ["init", "repo"]).success();
        let work = env.work_dir("repo");
        work.run_jj(["describe", "-m", "ORIGINAL_TEXT"]).success();
        env.add_config(r#"templates.log = '"HISTORY_READY\n"'"#);
        let config = env.env_root().join("tui");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(config.join("config.toml"), "[askpass]\nenabled = false\n").unwrap();
        let (mut child, mut master, _slave, _original) = start_terminal(&env, work.root(), &config);
        wait_for(&mut master, "HISTORY_READY");
        master.write_all(b"\r").unwrap();
        wait_for(&mut master, "ORIGINAL_TEXT");
        if concurrent {
            work.run_jj(["describe", "-m", "EXTERNAL_TEXT"]).success();
        }
        master
            .write_all(b"\x18DRAFT_TEXT\rSECOND_LINE\x13")
            .unwrap();
        if concurrent {
            wait_for(&mut master, "changed");
            master.write_all(b"\x1b").unwrap();
            wait_for(&mut master, "Discard");
            master.write_all(b"y").unwrap();
        } else {
            wait_for(&mut master, "✓");
        }
        master.write_all(b"q").unwrap();
        wait_for(&mut master, "\x1b[?1049l");
        assert!(child.0.wait().unwrap().success());
        let stored = work
            .run_jj([
                "--ignore-working-copy",
                "log",
                "-r",
                "@",
                "--no-graph",
                "-T",
                "description",
            ])
            .success();
        let expected = if concurrent {
            "EXTERNAL_TEXT\n"
        } else {
            "DRAFT_TEXT\nSECOND_LINE\n"
        };
        assert_eq!(stored.stdout.raw(), expected);
    }
}

#[cfg(feature = "watchman")]
#[test]
fn history_pages_and_quit_while_watchman_is_unresponsive() {
    use std::os::unix::net::UnixListener;

    let mut env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["describe", "-m", "OLDER_PAGE"]).success();
    work.run_jj(["new", "-m", "INITIAL_PAGE"]).success();
    work.write_file("dirty", "not snapshotted");
    let socket = env.env_root().join("watchman.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    env.add_env_var("WATCHMAN_SOCK", socket);
    env.add_config(
        r#"
        templates.log = 'description.first_line() ++ "\n"'
        [[--scope]]
        --when.commands = ["util snapshot"]
        fsmonitor.backend = "watchman"
    "#,
    );
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[revisions]\nlog_batch_size = 1\n",
    )
    .unwrap();
    let work = env.work_dir("repo");
    let (mut child, mut master, slave, original) = start_terminal(&env, work.root(), &config);
    wait_for(&mut master, "INITIAL_PAGE");
    let start = Instant::now();
    let (_stalled_connection, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "missing Watchman query"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("{err}"),
        }
    };
    master.write_all(b"j").unwrap();
    wait_for(&mut master, "OLDER_PAGE");
    master.write_all(b"q").unwrap();
    wait_for(&mut master, "\x1b[?1049l");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "quit waited on Watchman");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(nix::sys::termios::tcgetattr(&slave).unwrap(), original);
    let files = work
        .run_jj(["--ignore-working-copy", "file", "list"])
        .success();
    assert_eq!(files.stdout.raw(), "");
}

#[test]
fn read_only_preview_tracks_external_rewrites_after_returning_to_a_row() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["describe", "-m", "PARENT"]).success();
    work.run_jj(["new", "-m", "CHILD"]).success();
    env.add_config(r#"
        templates.log = '"HISTORY " ++ description.first_line() ++ "\nsecond line\n"'
        templates.show = 'if(description.first_line() == "PARENT", "BBBBBBBB", if(description.first_line() == "CHILD", "AAAAAAAA", "ZZZZZZZZ"))'
        ui.diff-formatter = ":summary"
    "#);
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[askpass]\nenabled = false\n[revisions]\nlog_batch_size = 2\n",
    )
    .unwrap();
    let (mut child, mut master, _slave, _original) = start_terminal_with(
        &env,
        work.root(),
        &config,
        12,
        &["--ignore-working-copy", "-r", "@ | @-"],
    );
    wait_for(&mut master, "HISTORY");
    master.write_all(b"p").unwrap();
    wait_for(&mut master, "AAAAAAAA");
    master.write_all(b"j").unwrap();
    wait_for(&mut master, "BBBBBBBB");
    master.write_all(b"k").unwrap();
    wait_for(&mut master, "AAAAAAAA");
    work.run_jj(["describe", "-m", "CHANGED"]).success();
    master.write_all(b"jk").unwrap();
    wait_for(&mut master, "ZZZZZZZZ");
    master.write_all(b"q").unwrap();
    wait_for(&mut master, "\x1b[?1049l");
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn multiline_merge_history_pages_on_a_small_terminal() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["describe", "-m", "COMMON_BASE"]).success();
    work.run_jj(["new", "-m", "LEFT_PARENT"]).success();
    work.run_jj(["new", "@-", "-m", "RIGHT_PARENT"]).success();
    work.run_jj(["new", "@", "description(LEFT_PARENT)", "-m", "MERGE_TIP"])
        .success();
    env.add_config(r#"templates.log = 'description.first_line() ++ "\nline two\nline three\n"'"#);
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[askpass]\nenabled = false\n[revisions]\nlog_batch_size = 4\n",
    )
    .unwrap();
    let (mut child, mut master, _slave, _original) = start_terminal_with(
        &env,
        work.root(),
        &config,
        7,
        &["--ignore-working-copy", "-r", "::@ ~ root()"],
    );
    wait_for(&mut master, "MERGE_TIP");
    // Let navigation and the automatically requested page remainder interleave.
    let start = Instant::now();
    let mut output = Vec::new();
    loop {
        master.write_all(b"j").unwrap();
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut fd, 1, 50) } > 0 {
            let mut buf = [0; 8192];
            let n = master.read(&mut buf).unwrap();
            output.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&output).contains("COMMON_BASE") {
                break;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "missing merge ancestor"
        );
    }
    master.write_all(b"q").unwrap();
    wait_for(&mut master, "\x1b[?1049l");
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn absorb_can_move_text_to_a_child_selected_in_the_terminal() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("file", "base\n");
    work.run_jj(["new", "-m", "ABSORB_PARENT"]).success();
    work.write_file("file", "parent\n");
    work.run_jj(["new", "-m", "ABSORB_CHILD"]).success();
    work.write_file("file", "child\n");
    work.run_jj(["util", "snapshot"]).success();
    env.add_config(
        r#"
        templates.show = 'if(description.first_line() == "ABSORB_PARENT", "PPPPPPPP", "CCCCCCCC")'
        ui.diff-formatter = ":summary"
    "#,
    );
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("config.toml"), "[askpass]\nenabled = false\n").unwrap();

    let (mut child, mut master, _slave, _original) =
        start_terminal_with(&env, work.root(), &config, 24, &["-r", "@ | @-"]);
    wait_for(&mut master, "ABSORB_PARENT");
    master.write_all(b"p").unwrap();
    wait_for(&mut master, "CCCCCCCC");
    master.write_all(b"j").unwrap();
    wait_for(&mut master, "PPPPPPPP");
    master.write_all(b"A").unwrap();
    wait_for(&mut master, "absorb");
    master.write_all(b"k ").unwrap();
    wait_for(&mut master, "↓");
    master.write_all(b"\r").unwrap();
    // The terminal may move the cursor between words when drawing the toast.
    wait_for(&mut master, "Absorbed");
    master.write_all(b"q").unwrap();
    wait_for(&mut master, "\x1b[?1049l");
    assert!(child.0.wait().unwrap().success());

    assert_eq!(
        work.run_jj(["file", "show", "-r", "@-", "file"])
            .success()
            .stdout
            .into_raw(),
        "base\n"
    );
    assert_eq!(
        work.run_jj(["file", "show", "file"])
            .success()
            .stdout
            .into_raw(),
        "child\n"
    );
}

#[test]
fn move_one_of_two_local_bookmarks_to_a_sibling_in_the_terminal() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["new", "-m", "DESTINATION"]).success();
    work.run_jj(["bookmark", "create", "destination"]).success();
    work.run_jj(["new", "root()", "-m", "SOURCE"]).success();
    work.run_jj(["bookmark", "create", "alpha", "topic"])
        .success();
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("config.toml"), "[askpass]\nenabled = false\n").unwrap();

    let (mut child, mut master, _slave, _original) =
        start_terminal_with(&env, work.root(), &config, 24, &["-r", "@ | destination"]);
    wait_for(&mut master, "DESTINATION");
    master.write_all(b"b").unwrap();
    wait_for(&mut master, "Choose destination");
    master.write_all(b"mjm\r").unwrap();
    wait_for(&mut master, "move bookmark");
    master.write_all(b"j\r").unwrap();
    wait_for(&mut master, "Moved");
    master.write_all(b"q").unwrap();
    wait_for(&mut master, "\x1b[?1049l");
    assert!(child.0.wait().unwrap().success());

    for (bookmark, expected) in [("alpha", "SOURCE"), ("topic", "DESTINATION")] {
        assert_eq!(
            work.run_jj([
                "log",
                "--no-graph",
                "-r",
                bookmark,
                "-T",
                "description.first_line()"
            ])
            .success()
            .stdout
            .into_raw(),
            expected
        );
    }
}

#[test]
fn move_a_bookmark_to_an_unbookmarked_cursor_in_the_terminal() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["new", "-m", "SOURCE"]).success();
    work.run_jj(["bookmark", "create", "topic"]).success();
    work.run_jj(["new", "-m", "DESTINATION"]).success();
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("config.toml"), "[askpass]\nenabled = false\n").unwrap();

    let (child, mut master, _slave, _original) =
        start_terminal_with(&env, work.root(), &config, 24, &["-r", "@"]);
    wait_for(&mut master, "DESTINATION");
    master.write_all(b"b").unwrap();
    // A differential repaint may reuse the 'e' already on screen in "delete".
    wait_for(&mut master, "'topic' here");
    master.write_all(b"m\r").unwrap();
    let start = Instant::now();
    loop {
        let target = work
            .run_jj([
                "log",
                "--ignore-working-copy",
                "--no-graph",
                "-r",
                "topic",
                "-T",
                "description.first_line()",
            ])
            .success()
            .stdout
            .into_raw();
        if target == "DESTINATION" {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "topic still points to {target}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(child);
}

#[test_case::test_case(false)]
#[test_case::test_case(true)]
fn idle_history_releases_maintenance_and_reloads_after_fetch(ignore_working_copy: bool) {
    let env = TestEnvironment::default();
    let remote = testutils::git::init_bare(env.env_root().join("remote"));
    testutils::git::add_commit(&remote, "refs/heads/topic", "a", b"1", "FIRST_REMOTE", &[]);
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["remote", "add", "origin", remote.path().to_str().unwrap()])
        .success();
    work.run_jj(["describe", "-m", "NEXT_PAGE"]).success();
    work.run_jj(["new", "-m", "OLD_PAGE"]).success();
    env.add_config(r#"templates.log = 'description.first_line() ++ "\n"'"#);
    let config = env.env_root().join("tui");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[askpass]\nenabled = false\n[revisions]\nlog_batch_size = 1\n",
    )
    .unwrap();
    let mut args = vec!["-r", "::@ ~ root()"];
    if ignore_working_copy {
        args.push("--ignore-working-copy");
    }
    let (mut child, mut master, _slave, _original) =
        start_terminal_with(&env, work.root(), &config, 18, &args);
    wait_for(&mut master, "OLD_PAGE");
    let maintenance = File::options()
        .read(true)
        .write(true)
        .open(work.root().join(".kk/repo/maintenance.lock"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Err(error) = maintenance.try_lock() {
        assert!(
            Instant::now() < deadline,
            "idle history still holds maintenance: {error}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    maintenance.unlock().unwrap();

    work.run_jj(["fetch", "--branch", "topic"]).success();
    work.run_jj(["--ignore-working-copy", "fetch", "--branch", "topic"])
        .success();
    testutils::git::add_commit(
        &remote,
        "refs/heads/finite",
        "b",
        b"2",
        "SECOND_REMOTE",
        &[],
    );
    work.run_jj(["fetch", "--branch", "finite", "--depth", "1"])
        .success();
    work.run_jj(["describe", "-m", "FRESH_TIP"]).success();
    master.write_all(b"j").unwrap();
    wait_for(&mut master, "FRESH_TIP");
    master.write_all(b"q").unwrap();
    wait_for(&mut master, "\x1b[?1049l");
    assert!(child.0.wait().unwrap().success());
}
