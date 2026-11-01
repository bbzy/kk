// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::Digest as _;
use sha2::Sha256;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn file_digest(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&fs::read(path).with_context(|| format!("read {}", path.display()))?)
        .with_context(|| format!("parse {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("file has no parent")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        drop(fs::remove_file(&temp));
    }
    result
}

pub fn lock_file(path: &Path) -> Result<File> {
    fs::create_dir_all(path.parent().context("lock has no parent")?)?;
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?)
}

pub fn lock_busy(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => {
            file.unlock()?;
            Ok(false)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub fn lock_with_progress(
    file: &File,
    path: &Path,
    description: &str,
    mut report: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    match file.try_lock() {
        Ok(()) => return Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    report(&format!("Waiting for {description}: {}", path.display()))?;
    file.lock()
        .with_context(|| format!("acquire lock {}", path.display()))?;
    report(&format!("Acquired {description}: {}", path.display()))
}

pub fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.is_absolute(),
        "expected relative path: {}",
        path.display()
    );
    ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "path escapes its root: {}",
        path.display()
    );
    Ok(())
}

pub fn absolute(base: &Path, path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut result = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    if result.exists() {
        return Ok(result.canonicalize()?);
    }
    let mut suffix = Vec::new();
    let mut existing = result.as_path();
    while !existing.exists() {
        suffix.push(existing.file_name().context("invalid path")?.to_owned());
        existing = existing.parent().context("invalid path")?;
    }
    let mut resolved = existing.canonicalize()?;
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

pub fn contained(root: &Path, child: &Path) -> Result<PathBuf> {
    relative(child)?;
    let resolved = absolute(root, child)?;
    ensure!(
        resolved.starts_with(root.canonicalize()?),
        "path escapes {}: {}",
        root.display(),
        child.display()
    );
    Ok(resolved)
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid job ID"
    );
    Ok(())
}

pub fn default_shell() -> Result<PathBuf> {
    let mut buffer = vec![0u8; 16384];
    loop {
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result = std::ptr::null_mut();
        let code = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                &raw mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &raw mut result,
            )
        };
        if code == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        ensure!(
            code == 0 && !result.is_null(),
            "cannot resolve account shell (error {code})"
        );
        let shell = unsafe { std::ffi::CStr::from_ptr(entry.pw_shell) }.to_str()?;
        return Ok(if shell.is_empty() {
            PathBuf::from("/bin/sh")
        } else {
            PathBuf::from(shell)
        });
    }
}

pub fn run_shell(
    command: &str,
    cwd: &Path,
    env: &std::collections::BTreeMap<String, crate::config::EnvValue>,
) -> Result<i32> {
    let env = env.iter().map(|(key, value)| {
        let inherited = std::env::var_os(key);
        (key, value.resolve(inherited.as_deref()))
    });
    let status = Command::new(default_shell()?)
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env_remove("KK_REMOTE_BUILD_INTERNAL")
        .env_remove("KK_REMOTE_BUILD_JOB")
        .env_remove("KK_REMOTE_BUILD_LOCKS")
        .env_remove("KK_REMOTE_BUILD_WORK_LOCKS")
        .envs(env)
        .stdin(Stdio::null())
        .status()
        .context("execute account shell")?;
    Ok(exit_code(status))
}

pub fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

// Keep a lease across exec, including descendants, so a surviving build cannot be overwritten.
pub fn inheritable(file: &File) -> Result<()> {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    ensure!(
        flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } >= 0,
        "cannot inherit task lease: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

pub fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "refusing symlink directory {}",
        path.display()
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn check_host(host: &str) -> Result<()> {
    if host.is_empty()
        || host.starts_with('-')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
    {
        bail!("host must be an SSH alias or user@hostname; use SSH config for ports/IPv6");
    }
    Ok(())
}
