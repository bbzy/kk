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
        eprintln!(
            "Fetching reference {}",
            args.last().unwrap().to_string_lossy()
        );
        let terminal = std::env::var_os("KK_TEST_TERMINAL");
        if let Some(path) = &terminal {
            let mut tty = std::fs::OpenOptions::new().write(true).open(path)?;
            write!(tty, "Git password: ")?;
            std::thread::sleep(Duration::from_millis(750));
            writeln!(tty, "answered")?;
        }
        if std::env::var_os("GIT_LFS_FORCE_PROGRESS").is_some() {
            print!("Downloading LFS objects:  25% (1/4), 4 MB | 2 MB/s\r");
            std::io::stdout().flush()?;
            if terminal.is_some() {
                std::thread::sleep(Duration::from_millis(750));
            }
            let deadline = Instant::now() + Duration::from_secs(15);
            while !gate.join("resume").exists() {
                // The interrupt test can drop its temporary directory after kk exits.
                if !gate.try_exists()? {
                    return Ok(());
                }
                assert!(Instant::now() < deadline, "LFS transfer was never resumed");
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("Downloading LFS objects: 100% (4/4), 16 MB | 2 MB/s, done.");
        }
        if gate.join("fail").exists() {
            eprint!("remote: rejected by policy\r\n");
            eprintln!("Fetching reference refs/heads/topic failed: access denied");
            eprintln!("error transferring sample: remote missing object");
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
