// Copyright 2026 The KK Authors
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;

// Drain both pipes concurrently, including Git's carriage-return progress lines.
pub(super) fn run(
    command: &mut Command,
    input: Option<&[u8]>,
    mut report: impl FnMut(Vec<u8>),
) -> io::Result<Output> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = thread::scope(|scope| -> io::Result<_> {
        let stdin = child.stdin.take();
        let stdin_writer = scope.spawn(move || {
            if let (Some(mut stdin), Some(input)) = (stdin, input) {
                stdin.write_all(input)?;
            }
            Ok::<_, io::Error>(())
        });
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let stdout_reader = scope.spawn(move || {
            let mut data = Vec::new();
            stdout.read_to_end(&mut data)?;
            Ok::<_, io::Error>(data)
        });
        let mut stderr = child.stderr.take().expect("stderr is piped");
        let (sender, receiver) = mpsc::sync_channel(16);
        let stderr_reader = scope.spawn(move || {
            let mut buffer = [0; 4096];
            loop {
                let count = match stderr.read(&mut buffer) {
                    Ok(count) => count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                    return Ok::<_, io::Error>(());
                }
            }
        });
        let mut stderr = Vec::new();
        let mut line = Vec::new();
        for data in receiver {
            stderr.extend_from_slice(&data);
            for byte in data {
                if matches!(byte, b'\r' | b'\n') {
                    if !line.is_empty() {
                        report(std::mem::take(&mut line));
                    }
                } else {
                    line.push(byte);
                }
            }
        }
        if !line.is_empty() {
            report(line);
        }
        stderr_reader
            .join()
            .expect("stderr reader does not panic")?;
        let stdout = stdout_reader
            .join()
            .expect("stdout reader does not panic")?;
        let input_result = stdin_writer.join().expect("stdin writer does not panic");
        Ok((stdout, stderr, input_result))
    });
    let status = child.wait()?;
    let (stdout, stderr, input_result) = output?;
    if status.success() {
        input_result?;
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write as _;
    use std::time::Duration;
    use std::time::Instant;

    use super::*;

    fn child_name() -> String {
        format!("{}::child", module_path!().split_once("::").unwrap().1)
    }

    #[test]
    #[ignore = "invoked as a subprocess by the progress tests"]
    fn child() {
        if std::env::var("KK_PROGRESS_CHILD").unwrap() == "failure" {
            eprint!("fatal: test transport failure\r\n");
            std::process::exit(7);
        }
        let directory =
            std::path::PathBuf::from(std::env::var_os("KK_PROGRESS_DIRECTORY").unwrap());
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        fs::write(directory.join("input-size"), input.len().to_string()).unwrap();
        let watchdog_directory = directory.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(10));
            if !watchdog_directory.join("done").exists() {
                std::process::exit(99);
            }
        });
        eprint!("Receiving objects: 10% (1/10)\r");
        std::io::stderr().flush().unwrap();
        let started = Instant::now();
        while !directory.join("line-seen").exists() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "progress was buffered until exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
        std::io::stdout()
            .write_all(&vec![b'x'; 256 * 1024])
            .unwrap();
        eprint!("Receiving objects: 100% (10/10)\r\nResolving deltas: 100% (2/2)\n");
        fs::write(directory.join("done"), "done").unwrap();
    }

    #[test]
    fn streams_progress_while_draining_stdout() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg(child_name())
            .args(["--ignored", "--nocapture"])
            .env("KK_PROGRESS_CHILD", "success")
            .env("KK_PROGRESS_DIRECTORY", directory.path());
        let mut lines = Vec::new();
        let input = vec![b'i'; 256 * 1024];
        let output = run(&mut command, Some(&input), |line| {
            if line.starts_with(b"Receiving objects: 10%") {
                assert!(!directory.path().join("done").exists());
                fs::write(directory.path().join("line-seen"), "seen").unwrap();
            }
            lines.push(String::from_utf8(line).unwrap());
        })
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.len() >= 256 * 1024);
        assert_eq!(
            fs::read_to_string(directory.path().join("input-size")).unwrap(),
            input.len().to_string()
        );
        assert_eq!(
            lines,
            [
                "Receiving objects: 10% (1/10)",
                "Receiving objects: 100% (10/10)",
                "Resolving deltas: 100% (2/2)"
            ]
        );
    }

    #[test]
    fn preserves_stderr_and_failure_status() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg(child_name())
            .args(["--ignored", "--nocapture"])
            .env("KK_PROGRESS_CHILD", "failure");
        let output = run(&mut command, Some(&vec![b'i'; 256 * 1024]), |_| {}).unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stderr, b"fatal: test transport failure\r\n");
    }
}
