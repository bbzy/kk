// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Hold a successful real Git transfer just before the caller observes completion.

use std::process::Command;
use std::time::Duration;
use std::time::Instant;

fn main() -> std::io::Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if let Some(path) = std::env::var_os("KK_TEST_LFS_METER")
        && args.iter().any(|arg| arg == "lfs")
    {
        use std::io::Write as _;
        let gate = std::path::PathBuf::from(path);
        eprintln!("Fetching reference test");
        if std::env::var_os("GIT_LFS_FORCE_PROGRESS").is_some() {
            print!("Downloading LFS objects:  25% (1/4), 4 MB | 2 MB/s\r");
            std::io::stdout().flush()?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while !gate.join("resume").exists() {
                assert!(Instant::now() < deadline, "LFS transfer was never resumed");
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("Downloading LFS objects: 100% (4/4), 16 MB | 2 MB/s, done.");
        }
        if gate.join("fail").exists() {
            println!("transfer failed after first object");
            std::process::exit(1);
        }
        return Ok(());
    }
    let Some(gate) = std::env::var_os("KK_TEST_FETCH_GATE") else {
        let status = Command::new("git").args(&args).status()?;
        std::process::exit(status.code().unwrap_or(1));
    };
    let gate = std::path::PathBuf::from(gate);
    if args.iter().any(|arg| arg == "update-ref") && gate.join("reject-second-update").exists() {
        if gate.join("pruned").exists() {
            std::fs::remove_file(gate.join("reject-second-update"))?;
            eprintln!("rejected update after pruning");
            std::process::exit(1);
        }
        std::fs::write(gate.join("pruned"), [])?;
    }
    let status = Command::new("git").args(&args).status()?;
    if status.success() && args.iter().any(|arg| arg == "fetch") {
        if gate.join("meter").exists() {
            assert!(args.iter().any(|arg| arg == "--progress"));
            eprint!("Receiving objects:  50% (2/4), 2 KiB | 1 KiB/s\r");
        }
        let git_dir = args.windows(2).find(|args| args[0] == "--git-dir").unwrap();
        std::fs::write(
            gate.join("staging"),
            git_dir[1].to_string_lossy().as_bytes(),
        )?;
        std::fs::write(gate.join("ready"), [])?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !gate.join("resume").exists() {
            assert!(Instant::now() < deadline, "fetch was never resumed");
            std::thread::sleep(Duration::from_millis(10));
        }
        if gate.join("fail").exists() {
            std::process::exit(1);
        }
    }

    std::process::exit(status.code().unwrap_or(1));
}
