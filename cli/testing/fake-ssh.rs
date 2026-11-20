// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Test transport that launches the real endpoint and records bundle transfers.

use std::io::BufRead as _;
use std::io::Read as _;
use std::io::Write as _;
use std::process::Command;
use std::process::Stdio;

fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if std::env::var_os("KK_TEST_RBUILD").is_some() {
        let command: &[&str] = match args.as_slice() {
            [flag, option, batch, separator, host, command]
                if flag == "-T"
                    && option == "-o"
                    && batch == "BatchMode=yes"
                    && separator == "--"
                    && host == "test-host"
                    && command == "kk rbuild --internal-rpc" =>
            {
                &["rbuild", "--internal-rpc"]
            }
            [flag, separator, host, command]
                if flag == "-T"
                    && separator == "--"
                    && host == "test-host"
                    && command == "kk bundle sync-receive" =>
            {
                &["bundle", "sync-receive"]
            }
            _ => panic!("Unexpected SSH invocation: {args:?}"),
        };
        if let Some(path) = std::env::var_os("KK_TEST_RBUILD_CONNECTIONS") {
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            writeln!(log, "{}", command.join(" "))?;
        }

        if command == ["rbuild", "--internal-rpc"]
            && let Ok(version) = std::env::var("KK_TEST_RBUILD_OLD_PROTOCOL")
        {
            let version: u32 = version.parse().expect("test protocol version");
            println!(r#"{{"result":"hello","version":{version},"platform":"linux"}}"#);
            return Ok(());
        }

        if command == ["rbuild", "--internal-rpc"]
            && let Ok(frame) = std::env::var("KK_TEST_RBUILD_DISCONNECT_AFTER")
        {
            disconnect_after_response(command, &frame)?;
            return Ok(());
        }

        let status = Command::new(std::env::var_os("KK_TEST_SYNC_BINARY").unwrap())
            .args(command)
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
    assert_eq!(args, ["-T", "--", "test-host", "kk bundle sync-receive"]);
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
    std::process::exit(status.code().unwrap_or(1));
}

fn disconnect_after_response(command: &[&str], frame: &str) -> std::io::Result<()> {
    let mut child = Command::new(std::env::var_os("KK_TEST_SYNC_BINARY").unwrap())
        .args(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    std::thread::spawn(move || std::io::copy(&mut std::io::stdin(), &mut input));
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        if output.read_line(&mut line)? == 0 {
            break;
        }

        let response: serde_json::Value = serde_json::from_str(&line)?;
        std::io::stdout().write_all(line.as_bytes())?;
        std::io::stdout().flush()?;
        if response["result"] == frame {
            // Closing the transport must leave detached build workers alive.
            std::process::exit(255);
        }
    }

    let status = child.wait()?;
    std::process::exit(status.code().unwrap_or(1));
}
