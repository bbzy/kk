// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;

use crate::ui::Ui;

#[derive(Deserialize)]
struct WatchList {
    roots: Vec<PathBuf>,
}

async fn request(command: &str, path: Option<&Path>) -> io::Result<Output> {
    let mut process = Command::new("watchman");
    process.args(["--no-spawn", "--no-local", "--output-encoding=json"]);
    if let Some(socket) = std::env::var_os("WATCHMAN_SOCK") {
        #[cfg(windows)]
        process.arg("--named-pipe-path");
        #[cfg(not(windows))]
        process.arg("--unix-listener-path");
        process.arg(socket);
    }
    process.arg(command).args(path).kill_on_drop(true);
    let run = async { tokio::time::timeout(Duration::from_secs(2), process.output()).await? };
    match tokio::runtime::Handle::try_current() {
        Ok(_) => run.await,
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(run),
    }
}

pub(super) async fn release_workspace_roots(ui: &Ui, paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }

    // watch-project would register a watch and can resolve to a shared ancestor.
    // Only delete exact roots already listed by the running daemon.
    let output = match request("watch-list", None).await {
        Ok(output) if output.status.success() => output,
        result => {
            tracing::debug!(?result, "Could not list active Watchman roots");
            return Ok(());
        }
    };
    let list: WatchList = match serde_json::from_slice(&output.stdout) {
        Ok(list) => list,
        Err(err) => {
            writeln!(ui.warning_default(), "Could not read Watchman roots: {err}")?;
            return Ok(());
        }
    };
    for root in list.roots {
        if !paths.contains(&root) {
            continue;
        }
        let error = match request("watch-del", Some(&root)).await {
            Ok(output) if output.status.success() => {
                tracing::debug!(?root, "Released Watchman workspace root");
                continue;
            }
            Ok(output) => {
                let detail = if output.stderr.is_empty() {
                    &output.stdout
                } else {
                    &output.stderr
                };
                format!("{} {}", output.status, String::from_utf8_lossy(detail).trim())
            }
            Err(err) => err.to_string(),
        };
        writeln!(
            ui.warning_default(),
            "Could not release Watchman root '{}': {error}",
            root.display()
        )?;
    }
    Ok(())
}
