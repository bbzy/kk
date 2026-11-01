// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Persistent remote execution, with version-control operations supplied by kk.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod artifacts;
mod client;
mod config;
mod protocol;
mod remote;
pub mod source;
mod util;

use std::io;
use std::path::Path;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
pub use config::Cli as RemoteBuildArgs;
pub use source::Repository;
pub use source::Source;
pub use source::SourceBackend;

/// Runs a public command or a detached worker using the same kk executable.
pub fn execute(cli: &RemoteBuildArgs, cwd: &Path, source: &impl SourceBackend) -> Result<i32> {
    if cli.internal_rpc {
        remote::serve(source, &mut io::stdin().lock(), &mut io::stdout().lock())?;
        return Ok(0);
    }
    match std::env::var("KK_REMOTE_BUILD_INTERNAL").as_deref() {
        Ok("rpc") => {
            remote::serve(source, &mut io::stdin().lock(), &mut io::stdout().lock())?;
            return Ok(0);
        }
        Ok("remote-worker") => {
            remote::worker(source)?;
            return Ok(0);
        }
        Ok("local-worker") => {
            client::local_worker()?;
            return Ok(0);
        }
        Ok(_) => bail!("invalid remote-build internal process mode"),
        Err(_) => {}
    }
    let cwd = cwd.canonicalize()?;
    if let Some(config::Action::Init) = cli.action {
        let path = config::init(&cwd)?;
        println!("Created {}", path.display());
        println!("Edit host, command and artifacts, then run 'kk rbuild debug'.");
        return Ok(0);
    }
    let executable = std::env::current_exe()?;
    if let Some(operation @ ("status" | "logs" | "fetch")) = cli.profile.as_deref() {
        ensure!(
            cli.host.is_none()
                && cli.local_dir.is_none()
                && cli.remote_dir.is_none()
                && cli.remote_repo_dir.is_none()
                && cli.remote_work_dir.is_none()
                && cli.build_dir.is_none()
                && cli.command.is_none()
                && cli.artifacts.is_empty()
                && cli.output_dir.is_none()
                && cli.post_command.is_none()
                && cli.post_dir.is_none()
                && cli.env.is_empty(),
            "build options cannot change an existing job"
        );
        let id = cli.job_id.as_deref().context("job ID is required")?;
        let (directory, job) = client::load(&config::state_dir(&cwd), id)?;
        return match operation {
            "status" => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&client::status(&job, &directory)?)?
                );
                Ok(0)
            }
            "logs" => client::logs(&job, &directory),
            "fetch" => client::fetch(&directory, &executable),
            _ => unreachable!(),
        };
    }
    let config = config::resolve(cli, &cwd)?;
    client::run(config, source, &executable)
}

#[cfg(test)]
mod tests;
