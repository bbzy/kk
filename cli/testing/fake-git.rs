// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Hold a successful real Git transfer just before the caller observes completion.

use std::process::Command;
use std::time::Duration;
use std::time::Instant;

fn main() -> std::io::Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let gate = std::path::PathBuf::from(std::env::var_os("KK_TEST_FETCH_GATE").unwrap());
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
