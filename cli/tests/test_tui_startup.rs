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
        work.run_jj(["describe", "-m", "STARTUP_HISTORY"]).success();
        work.write_file("created-at-startup", "snapshotted in the background\n");
        let configuration = env.env_root().join("jjui");
        std::fs::create_dir(&configuration).unwrap();
        std::fs::write(
            configuration.join("config.toml"),
            "[askpass]\nenabled = false\n[revisions]\ntemplate = 'if(empty, \"PENDING\", \"UPDATED\") ++ \"\\n\"'\n",
        )
        .unwrap();
        let size = nix::pty::Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = nix::pty::openpty(Some(&size), None).unwrap();
        let mut master = File::from(pty.master);
        let slave = File::from(pty.slave);
        let original = nix::sys::termios::tcgetattr(&master).unwrap();
        let environment = env.new_jj_cmd();
        let mut command = Command::new(environment.get_program());
        command.env_clear().current_dir(work.root());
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
        let mut child = Running(command.spawn().unwrap());
        let started = Instant::now();
        let mut output = Vec::new();
        let mut queried = None;
        let mut replied = false;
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
            if !quit && text.contains("UPDATED") && (delay.is_none() || replied) {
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
                "created-at-startup",
            ])
            .success();
        assert_eq!(recorded.stdout.raw(), "snapshotted in the background\n");
    }
}
