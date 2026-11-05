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
pub use resources::HostQueries;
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
            config::Action::Build(args) => {
                let config = config::resolve(&args.as_cli(), &cwd)?;
                return client::run(config, source, &std::env::current_exe()?);
            }
            config::Action::List => {
                let profiles = build_profiles(&cwd)?;
                let mut queries = HostQueries::default();
                let hosts: Vec<_> = profiles.iter().flat_map(|p| p.hosts.clone()).collect();
                let pending = queries.pending(&hosts);
                let unique_hosts = pending.clone();
                std::thread::scope(|scope| {
                    let handles: Vec<_> = pending
                        .into_iter()
                        .map(|host| {
                            scope.spawn(move || {
                                let result =
                                    probe_host(&host, &std::sync::atomic::AtomicBool::new(false))
                                        .map_err(|error| format!("{error:#}"));
                                (host, result)
                            })
                        })
                        .collect();
                    for handle in handles {
                        let (host, result) = handle.join().expect("resource query panicked");
                        queries.received(host, result);
                    }
                });
                println!("Profiles:");
                let width = profiles
                    .iter()
                    .map(|profile| profile.name.as_deref().unwrap_or("defaults").len())
                    .max()
                    .unwrap_or(0);
                for profile in profiles {
                    println!(
                        "  {:width$}  {}",
                        profile.name.as_deref().unwrap_or("defaults"),
                        profile.hosts.join(", ")
                    );
                }
                println!("\nTargets:");
                let width = unique_hosts.iter().map(String::len).max().unwrap_or(0);
                for host in unique_hosts {
                    println!("  {host:width$}  {}", queries.status(&host));
                }
                return Ok(0);
            }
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
