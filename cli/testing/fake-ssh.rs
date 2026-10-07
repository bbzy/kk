// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Test transport that launches the real endpoint and records bundle transfers.

use std::io::Read as _;
use std::io::Write as _;
use std::process::Command;
use std::process::Stdio;

// Simulate the initiator closing the channel after a request or transfer header.
fn disconnect(
    source: &mut impl std::io::Read,
    target: &mut impl std::io::Write,
    capture: &mut impl std::io::Write,
    push: bool,
) -> std::io::Result<()> {
    loop {
        let mut header = [0; 8];
        source.read_exact(&mut header)?;
        let size = u64::from_le_bytes(header);
        assert!(size < 64 * 1024 * 1024);
        let mut body = vec![0; size as usize];
        source.read_exact(&mut body)?;
        capture.write_all(&header)?;
        capture.write_all(&body)?;
        target.write_all(&header)?;
        target.write_all(&body)?;
        target.flush()?;

        let frame: serde_json::Value = serde_json::from_slice(&body)?;
        if !push || frame.get("bytes").is_some() {
            return Ok(());
        }
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert_eq!(args, ["-T", "--", "test-host", "kk bundle sync-receive"]);
    if std::env::var_os("KK_TEST_SSH_FAILURE").is_some() {
        eprintln!("Connecting to peer");
        std::thread::sleep(std::time::Duration::from_millis(150));
        eprintln!("Final SSH diagnostic");
        std::process::exit(255);
    }
    if std::env::var_os("KK_TEST_SSH_PROMPT").is_some() {
        eprint!("SSH passphrase: ");
        std::thread::sleep(std::time::Duration::from_millis(850));
        if std::env::var_os("KK_TEST_SSH_TTY_ANSWER").is_none() {
            eprintln!("answered");
        }
    }
    if std::env::var_os("KK_TEST_SYNC_OLD_PROTOCOL").is_some() {
        let hello = br#"{"type":"hello","version":1}"#;
        std::io::stdout().write_all(&(hello.len() as u64).to_le_bytes())?;
        std::io::stdout().write_all(hello)?;
        return Ok(());
    }

    if let Some(path) = std::env::var_os("KK_TEST_SYNC_EDIT_SOURCE") {
        std::fs::write(path, "written after snapshot")?;
    }

    let mut child = Command::new(std::env::var_os("KK_TEST_SYNC_BINARY").unwrap())
        .args(["bundle", "sync-receive"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut capture = std::fs::File::create(std::env::var_os("KK_TEST_SYNC_CAPTURE").unwrap())?;
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        if let Some(mode) = std::env::var_os("KK_TEST_SYNC_CLOSE_INPUT") {
            return disconnect(
                &mut std::io::stdin(),
                &mut input,
                &mut capture,
                mode == "push",
            );
        }

        let mut buffer = [0; 65536];
        loop {
            let count = std::io::stdin().read(&mut buffer)?;
            if count == 0 {
                break;
            }
            capture.write_all(&buffer[..count])?;
            input.write_all(&buffer[..count])?;
            input.flush()?;
        }
        Ok(())
    });
    let mut output = child.stdout.take().unwrap();
    loop {
        let mut header = [0; 8];
        match output.read_exact(&mut header) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err),
        }
        let size = u64::from_le_bytes(header);
        assert!(size < 64 * 1024 * 1024);
        let mut body = vec![0; size as usize];
        output.read_exact(&mut body)?;
        let frame: serde_json::Value = serde_json::from_slice(&body)?;
        if frame["type"] == "need"
            && let Some(path) = std::env::var_os("KK_TEST_SYNC_READ_RECEIVER")
        {
            let reader = Command::new(std::env::var_os("KK_TEST_SYNC_BINARY").unwrap())
                .current_dir(path)
                .args(["--ignore-working-copy", "log", "--no-graph", "-r", "@"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()?;
            assert!(
                reader.success(),
                "receiver must release its lock during transfer"
            );
        }
        if (frame["type"] == "done" || frame["type"] == "finished")
            && std::env::var_os("KK_TEST_SYNC_DROP_ACK").is_some()
        {
            std::process::exit(255);
        }
        std::io::stdout().write_all(&header)?;
        std::io::stdout().write_all(&body)?;
        std::io::stdout().flush()?;
        if let Some(bytes) = frame["bytes"].as_u64() {
            let capture =
                std::fs::File::create(std::env::var_os("KK_TEST_SYNC_BUNDLE_CAPTURE").unwrap())?;
            let mut capture = std::io::BufWriter::new(capture);
            let truncate = std::env::var_os("KK_TEST_SYNC_TRUNCATE").is_some();
            let length = if truncate { bytes / 2 } else { bytes };
            if length > 0 && std::env::var_os("KK_TEST_SYNC_PAUSE").is_some() {
                if std::env::var_os("KK_TEST_SSH_LATE_WARNING").is_some() {
                    eprint!("late SSH notice");
                }
                std::thread::sleep(std::time::Duration::from_millis(750));
                if std::env::var_os("KK_TEST_SSH_PROMPT").is_some()
                    && std::env::var_os("KK_TEST_SSH_TTY_ANSWER").is_none()
                {
                    eprintln!("remote notice");
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
            let mut remaining = length;
            let mut buffer = [0; 65536];
            while remaining != 0 {
                let size = remaining.min(buffer.len() as u64) as usize;
                output.read_exact(&mut buffer[..size])?;
                capture.write_all(&buffer[..size])?;
                std::io::stdout().write_all(&buffer[..size])?;
                remaining -= size as u64;
            }

            capture.flush()?;
            std::io::stdout().flush()?;
            if truncate {
                child.kill()?;
                child.wait()?;
                std::process::exit(255);
            }
        }
    }
    let status = child.wait()?;
    writer.join().unwrap()?;
    if std::env::var_os("KK_TEST_SSH_PROMPT").is_some() {
        eprint!("last SSH notice");
    }
    std::process::exit(status.code().unwrap_or(1));
}
