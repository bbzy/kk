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

struct ChildGuard(Child, Option<File>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.1.take();
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

#[test]
fn build_terminal_child() {
    let Ok(mode) = std::env::var("KK_TEST_BUILD_TERMINAL") else {
        return;
    };
    crate::cleanup_guard::init();
    let mut screen = super::Screen::enter(false, None).unwrap();
    let mut command = if mode == "success" {
        Command::new("/usr/bin/true")
    } else if mode == "failure" {
        Command::new("/usr/bin/false")
    } else {
        let mut command = Command::new("/bin/sleep");
        command.arg(if mode == "long" { "6" } else { "30" });
        command
    };
    let status = screen.build_command(&mut command).unwrap();
    assert_eq!(
        status.success(),
        matches!(mode.as_str(), "success" | "long")
    );
    drop(screen);
    eprintln!("BUILD_RETURNED");
}

fn read_until(master: &mut File, needle: &str, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut output = String::new();
    while Instant::now() < deadline {
        let mut descriptor = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut descriptor, 1, 100) } > 0 {
            let mut bytes = [0; 4096];
            match master.read(&mut bytes) {
                Ok(count) => output.push_str(&String::from_utf8_lossy(&bytes[..count])),
                Err(error) => panic!("PTY read: {error}; output: {output}"),
            }
            if output.contains(needle) {
                return;
            }
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "child exited before {needle}: {output}"
        );
    }
    panic!("missing {needle}: {output}");
}

#[test]
fn build_terminal_waits_for_a_new_key_after_success_failure_and_interrupt() {
    for mode in ["success", "failure", "interrupt", "long"] {
        let size = nix::pty::Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = nix::pty::openpty(Some(&size), None).unwrap();
        let master = File::from(pty.master);
        let slave = File::from(pty.slave);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tui::terminal::tests::build_terminal_child",
                "--nocapture",
            ])
            .env("KK_TEST_BUILD_TERMINAL", mode)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY.into(), 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = ChildGuard(command.spawn().unwrap(), Some(master));
        let master = child.1.as_mut().unwrap();
        if matches!(mode, "interrupt" | "long") {
            // Wait for the build's process group to own the terminal before sending SIGINT.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let group = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
                if group > 0 && group != child.0.id() as libc::pid_t {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "build did not acquire the terminal"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            if mode == "interrupt" {
                master.write_all(b"\x03").unwrap();
            } else {
                master.write_all(b"stale input\n").unwrap();
            }
        }
        read_until(master, "Press any key", &mut child.0);
        master.write_all(b"\x1b[<0;1;1M").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "mouse event dismissed output"
        );
        master.write_all(b"x").unwrap();
        read_until(master, "BUILD_RETURNED", &mut child.0);
        // macOS drains a session leader's PTY output during exit. Keep reading
        // the test harness footer instead of blocking in wait with a full PTY.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "terminal child did not exit");
            let mut descriptor = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&raw mut descriptor, 1, 20) } > 0 {
                let mut bytes = [0; 4096];
                let _output = master.read(&mut bytes);
            }
        }
    }
}
