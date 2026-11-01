// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Persistent remote execution, with version-control operations supplied by kk.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod artifacts;
mod build_files;
mod client;
mod config;
mod protocol;
mod remote;
mod resources;
pub mod source;
mod util;

use std::io;
use std::path::Path;

use anyhow::Result;
use anyhow::bail;
pub use config::BuildProfile;
pub use config::Cli as RemoteBuildArgs;
pub use config::build_profiles;
pub use resources::HostResources;
pub use resources::probe_host;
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
    if let Some(action) = &cli.action {
        match action {
            config::Action::Init => {
                let path = config::init(&cwd)?;
                println!("Created {}", path.display());
                println!("Edit host, command and artifacts, then run 'kk rbuild debug'.");
                return Ok(0);
            }
            config::Action::Status { job_id } => {
                let (directory, job) = client::load(&config::state_dir(&cwd), job_id)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&client::status(&job, &directory)?)?
                );
                return Ok(0);
            }
            config::Action::Logs { job_id } => {
                let (directory, job) = client::load(&config::state_dir(&cwd), job_id)?;
                return client::logs(&job, &directory);
            }
            config::Action::Fetch { job_id } => {
                let (directory, _) = client::load(&config::state_dir(&cwd), job_id)?;
                return client::fetch(&directory, &std::env::current_exe()?);
            }
        }
    }
    let executable = std::env::current_exe()?;
    let config = config::resolve(cli, &cwd)?;
    client::run(config, source, &executable)
}

#[cfg(test)]
mod tests;
