// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::io::Read;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;

use crate::protocol;
use crate::protocol::Request;
use crate::protocol::Response;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostResources {
    /// Aggregate busy CPU percentage over one 250 ms sample interval.
    pub cpu_percent: f64,
    /// Bytes in use, excluding reclaimable memory according to the host OS.
    pub memory_used: u64,
    /// Total physical memory in bytes.
    pub memory_total: u64,
}

/// One bounded, cancellable RPC. No repository or build state is opened remotely.
pub fn probe_host(host: &str, cancelled: &AtomicBool) -> Result<HostResources> {
    crate::util::check_host(host)?;
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "--",
        host,
        "kk rbuild --internal-rpc",
    ]);
    probe_command(&mut command, cancelled, Duration::from_secs(8))
}

fn probe_command(
    command: &mut Command,
    cancelled: &AtomicBool,
    timeout: Duration,
) -> Result<HostResources> {
    ensure!(
        !cancelled.load(Ordering::Relaxed),
        "resource query cancelled"
    );
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = (|| {
        let mut input = child.stdin.take().context("missing RPC input")?;
        protocol::send(&mut input, &Request::Resources)?;
        input.flush()?;
        drop(input);
        let mut output = child.stdout.take().context("missing RPC output")?;
        let mut error = child.stderr.take().context("missing SSH diagnostics")?;
        for fd in [output.as_raw_fd(), error.as_raw_fd()] {
            // Both pipes are owned here; nonblocking reads keep cancellation bounded.
            ensure!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } != -1,
                "cannot configure RPC pipe"
            );
        }

        let started = Instant::now();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        loop {
            ensure!(
                !cancelled.load(Ordering::Relaxed),
                "resource query cancelled"
            );
            ensure!(started.elapsed() < timeout, "resource query timed out");
            drain(&mut output, &mut stdout)?;
            drain(&mut error, &mut stderr)?;
            if let Some(status) = child.try_wait()? {
                drain(&mut output, &mut stdout)?;
                drain(&mut error, &mut stderr)?;
                ensure!(
                    status.success(),
                    "SSH: {}",
                    String::from_utf8_lossy(&stderr).trim()
                );
                break;
            }

            std::thread::sleep(Duration::from_millis(20));
        }

        parse_response(&stdout)
    })();
    drop(child.kill());
    drop(child.wait());
    result
}

fn parse_response(output: &[u8]) -> Result<HostResources> {
    let mut reader = std::io::Cursor::new(output);
    ensure!(
        matches!(
            protocol::receive(&mut reader)?,
            Response::Hello {
                version: protocol::VERSION,
                ..
            }
        ),
        "incompatible remote kk protocol"
    );
    match protocol::receive(&mut reader)? {
        Response::Resources { resources } => {
            ensure!(
                resources.cpu_percent.is_finite()
                    && (0.0..=100.0).contains(&resources.cpu_percent)
                    && resources.memory_total > 0
                    && resources.memory_used <= resources.memory_total,
                "invalid host resources"
            );
            Ok(resources)
        }
        Response::Error { message } => bail!("remote: {message}"),
        _ => bail!("remote kk does not support resource queries"),
    }
}

fn drain(reader: &mut impl Read, bytes: &mut Vec<u8>) -> Result<()> {
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                ensure!(
                    bytes.len() + count <= 64 * 1024,
                    "oversized resource response"
                );
                bytes.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(crate) fn sample() -> Result<HostResources> {
    let (total_before, idle_before) = cpu()?;
    std::thread::sleep(Duration::from_millis(250));
    let (total_after, idle_after) = cpu()?;
    let elapsed = total_after.saturating_sub(total_before);
    ensure!(elapsed > 0, "CPU counters did not advance");
    let idle = idle_after.saturating_sub(idle_before).min(elapsed);
    let (memory_used, memory_total) = memory()?;
    Ok(HostResources {
        cpu_percent: 100.0 * (elapsed - idle) as f64 / elapsed as f64,
        memory_used,
        memory_total,
    })
}

#[cfg(target_os = "linux")]
fn cpu() -> Result<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat")?;
    let values = text
        .lines()
        .next()
        .context("missing CPU counters")?
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(values.len() >= 5, "incomplete CPU counters");
    Ok((values.iter().sum(), values[3] + values[4]))
}

#[cfg(target_os = "linux")]
fn memory() -> Result<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/meminfo")?;
    let value = |name: &str| -> Result<u64> {
        let line = text
            .lines()
            .find(|line| line.starts_with(name))
            .context("missing memory counter")?;
        Ok(line
            .split_whitespace()
            .nth(1)
            .context("missing memory value")?
            .parse::<u64>()?
            * 1024)
    };
    let total = value("MemTotal:")?;
    Ok((total.saturating_sub(value("MemAvailable:")?), total))
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn cpu() -> Result<(u64, u64)> {
    // Mach writes exactly HOST_CPU_LOAD_INFO_COUNT integers into this structure.
    unsafe {
        let host = libc::mach_host_self();
        let mut info: libc::host_cpu_load_info = std::mem::zeroed();
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let result = libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut info).cast(),
            &raw mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        ensure!(
            result == libc::KERN_SUCCESS,
            "cannot read CPU counters: {result}"
        );
        Ok((
            info.cpu_ticks.iter().map(|&value| u64::from(value)).sum(),
            u64::from(info.cpu_ticks[libc::CPU_STATE_IDLE as usize]),
        ))
    }
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn memory() -> Result<(u64, u64)> {
    // Use active + wired + compressed pages; inactive cache is reclaimable.
    unsafe {
        let mut total = 0u64;
        let mut size = std::mem::size_of_val(&total);
        ensure!(
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut total).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0
            ) == 0,
            "cannot read total memory"
        );
        let host = libc::mach_host_self();
        let mut info: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut info).cast(),
            &raw mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        ensure!(
            result == libc::KERN_SUCCESS,
            "cannot read memory counters: {result}"
        );
        let page_size = libc::sysconf(libc::_SC_PAGESIZE);
        ensure!(page_size > 0, "invalid page size");
        let used = (u64::from(info.active_count)
            + u64::from(info.wire_count)
            + u64::from(info.compressor_page_count))
            * page_size as u64;
        Ok((used.min(total), total))
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_protocol_rejects_unsupported_and_invalid_responses() {
        let mut bytes = Vec::new();
        protocol::send(
            &mut bytes,
            &Response::Hello {
                version: protocol::VERSION,
                platform: "linux".into(),
            },
        )
        .unwrap();
        let hello = bytes.clone();
        protocol::send(
            &mut bytes,
            &Response::Resources {
                resources: HostResources {
                    cpu_percent: 42.0,
                    memory_used: 1024,
                    memory_total: 2048,
                },
            },
        )
        .unwrap();
        let result = parse_response(&bytes).unwrap();
        let mut fixture = tempfile::NamedTempFile::new().unwrap();
        fixture.write_all(&bytes).unwrap();
        // cat reads the fixture then stdin, keeping the RPC input pipe alive.
        let mut command = Command::new("/bin/cat");
        command.arg(fixture.path()).arg("-");
        let transported = probe_command(
            &mut command,
            &AtomicBool::new(false),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(transported.cpu_percent, 42.0);
        assert_eq!(result.cpu_percent, 42.0);
        assert_eq!(result.memory_used, 1024);
        let mut bytes = hello.clone();
        protocol::send(
            &mut bytes,
            &Response::Error {
                message: "unknown operation resources".into(),
            },
        )
        .unwrap();
        assert!(
            parse_response(&bytes)
                .unwrap_err()
                .to_string()
                .contains("unknown operation")
        );
        let mut bytes = hello;
        protocol::send(
            &mut bytes,
            &Response::Resources {
                resources: HostResources {
                    cpu_percent: 101.0,
                    memory_used: 3,
                    memory_total: 2,
                },
            },
        )
        .unwrap();
        assert!(parse_response(&bytes).is_err());
        assert!(
            parse_response(b"{\"result\":\"hello\",\"version\":0,\"platform\":\"linux\"}\n")
                .is_err()
        );
    }

    #[test]
    fn stalled_rpc_is_bounded_and_cancelled() {
        let start = Instant::now();
        let mut command = Command::new("/bin/sleep");
        command.arg("10");
        let error = probe_command(
            &mut command,
            &AtomicBool::new(false),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(2));
        let mut command = Command::new("/bin/sleep");
        command.arg("10");
        let error = probe_command(&mut command, &AtomicBool::new(true), Duration::from_secs(8))
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = cancelled.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            trigger.store(true, Ordering::Relaxed);
        });
        let error = probe_command(&mut command, &cancelled, Duration::from_secs(8)).unwrap_err();
        cancel_thread.join().unwrap();
        assert!(error.to_string().contains("cancelled"));
    }

    #[test]
    fn native_resource_sample_has_valid_units() {
        let resources = sample().unwrap();
        assert!((0.0..=100.0).contains(&resources.cpu_percent));
        assert!(resources.memory_total > 0);
        assert!(resources.memory_used <= resources.memory_total);
    }
}

/// Shared query cache for CLI listings and the interactive picker.
#[derive(Clone, Debug, Default)]
pub struct HostQueries {
    values: std::collections::BTreeMap<String, Option<Result<HostResources, String>>>,
}

impl HostQueries {
    pub fn pending(&mut self, hosts: &[String]) -> Vec<String> {
        let mut pending = Vec::new();
        for host in hosts {
            if !self.values.contains_key(host) {
                self.values.insert(host.clone(), None);
                pending.push(host.clone());
            }
        }
        pending
    }

    pub fn received(&mut self, host: String, result: Result<HostResources, String>) {
        self.values.insert(host, Some(result));
    }

    pub fn status(&self, host: &str) -> String {
        match self.values.get(host) {
            Some(Some(Ok(value))) => format!(
                "CPU {:.0}%  Memory {:.1}/{:.1} GiB",
                value.cpu_percent,
                value.memory_used as f64 / 1073741824.0,
                value.memory_total as f64 / 1073741824.0
            ),
            Some(Some(Err(error))) => format!("unavailable: {error}"),
            Some(None) => "querying…".into(),
            None => String::new(),
        }
    }
}
