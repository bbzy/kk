// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Test transport that launches the real receiver and records its input.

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
                    && command == "kk remote-build --internal-rpc" =>
            {
                &["remote-build", "--internal-rpc"]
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
        let status = Command::new(std::env::var_os("KK_TEST_SYNC_BINARY").unwrap())
            .args(command)
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
    assert_eq!(args, ["-T", "--", "test-host", "kk bundle sync-receive"]);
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
        if frame["type"] == "done" && std::env::var_os("KK_TEST_SYNC_DROP_ACK").is_some() {
            std::process::exit(255);
        }
        std::io::stdout().write_all(&header)?;
        std::io::stdout().write_all(&body)?;
        std::io::stdout().flush()?;
    }
    let status = child.wait()?;
    writer.join().unwrap()?;
    std::process::exit(status.code().unwrap_or(1));
}
