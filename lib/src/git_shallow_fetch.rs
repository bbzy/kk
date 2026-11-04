// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

//! Metadata-only inspection before fetching into a deliberately shallowed repo.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
#[cfg(feature = "git-network")]
use std::io::Read as _;
use std::process::Command;
use std::process::Stdio;

use bstr::ByteSlice as _;

use crate::backend::CommitId;
use crate::git::GitFetchRefExpression;
use crate::git::GitSidebandLineTerminator;
use crate::git::GitSubprocessCallback;
use crate::git_subprocess::GitSubprocessContext;
use crate::git_subprocess::GitSubprocessError;
use crate::ref_name::RemoteName;
use crate::shallow::ShallowState;

pub(crate) struct InspectedRef {
    pub source: String,
    pub oid: String,
}

pub(crate) struct Inspection {
    pub accepted: Vec<InspectedRef>,
    pub advertised: BTreeSet<String>,
}

fn error(err: impl std::fmt::Display + std::fmt::Debug) -> GitSubprocessError {
    GitSubprocessError::External(format!("{err:#?}"))
}

pub(crate) fn output(mut command: Command) -> Result<Vec<u8>, GitSubprocessError> {
    let output = command.output().map_err(error)?;
    if !output.status.success() {
        return Err(error(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

fn temporary_directory() -> io::Result<tempfile::TempDir> {
    match std::env::var_os("TEMP_DIR") {
        Some(path) => tempfile::Builder::new()
            .prefix("kk-fetch-inspect-")
            .tempdir_in(path),
        None => tempfile::Builder::new()
            .prefix("kk-fetch-inspect-")
            .tempdir(),
    }
}

/// Uses the negotiated transport directly, so lack of `filter` never silently
/// falls back to an unfiltered Git subprocess fetch.
#[cfg(feature = "git-network")]
fn receive_metadata(
    repo: &gix::Repository,
    remote_name: &RemoteName,
    ctx: &GitSubprocessContext,
    wants: &[gix::ObjectId],
    destination: &std::path::Path,
    depth: usize,
    budget: &mut u64,
) -> Result<bool, GitSubprocessError> {
    use gix::protocol;
    use protocol::transport::client::TransportWithoutIO as _;

    let remote = repo.find_remote(remote_name.as_str()).map_err(error)?;
    let mut connection = remote
        .connect(gix::remote::Direction::Fetch)
        .map_err(error)?;
    let credentials = |action| ctx.credentials(action);
    let url = connection.transport_mut().to_url().into_owned();
    if let Some(mut options) = repo
        .transport_options(
            url.as_bstr(),
            Some(remote_name.as_str().as_bytes().as_bstr()),
        )
        .map_err(error)?
    {
        // Bundled curl with rustls needs an explicit root store. Unlike the
        // system Git/curl it has no compiled-in CA bundle location.
        if let Some(http) =
            options.downcast_mut::<protocol::transport::client::blocking_io::http::Options>()
            && http.ssl_ca_info.is_none()
            && http.ssl_verify
        {
            http.ssl_ca_info = std::env::var_os("CURL_CA_BUNDLE")
                .or_else(|| std::env::var_os("SSL_CERT_FILE"))
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    [
                        "/etc/ssl/certs/ca-certificates.crt",
                        "/etc/pki/tls/certs/ca-bundle.crt",
                        "/etc/ssl/cert.pem",
                    ]
                    .into_iter()
                    .map(std::path::PathBuf::from)
                    .find(|path| path.is_file())
                });
        }
        connection
            .transport_mut()
            .configure(&*options)
            .map_err(error)?;
    }
    let handshake = protocol::handshake(
        connection.transport_mut(),
        protocol::transport::Service::UploadPack,
        credentials,
        Vec::new(),
        &mut gix::progress::Discard,
    )
    .map_err(error)?;
    let version = handshake.server_protocol_version;
    let mut features = protocol::Command::Fetch.default_features(version, &handshake.capabilities);
    features.retain(|(name, _)| {
        !matches!(
            *name,
            "thin-pack" | "sideband-all" | "packfile-uris" | "wait-for-done" | "include-tag"
        )
    });
    let mut args = protocol::fetch::Arguments::new(version, features, false);
    if !args.can_use_filter() || !args.can_use_shallow() {
        return Err(error(
            "remote does not support filtered shallow metadata inspection",
        ));
    }
    args.filter("tree:0");
    args.deepen(depth);
    for oid in wants {
        args.want(oid);
    }
    let mut reader = args.send(connection.transport_mut(), true).map_err(error)?;
    let response = protocol::fetch::Response::from_line_reader(version, &mut reader, true, false)
        .map_err(error)?;
    if !response.has_pack() {
        return Ok(false);
    }
    reader.set_progress_handler(Some(Box::new(|_, _| std::ops::ControlFlow::Continue(()))));
    let mut file = fs::File::create(destination).map_err(error)?;
    let copied = io::copy(&mut reader.by_ref().take(*budget + 1), &mut file).map_err(error)?;
    if copied > *budget {
        *budget = 0;
        return Err(error("commit metadata inspection exceeded 32 MiB budget"));
    }
    *budget -= copied;
    Ok(true)
}

// Library consumers without the optional transport can still use subprocess
// Git normally. In protected repositories they must skip unverifiable refs.
#[cfg(not(feature = "git-network"))]
fn receive_metadata(
    _repo: &gix::Repository,
    _remote_name: &RemoteName,
    _ctx: &GitSubprocessContext,
    _wants: &[gix::ObjectId],
    _destination: &std::path::Path,
    _depth: usize,
    _budget: &mut u64,
) -> Result<bool, GitSubprocessError> {
    Ok(false)
}

pub(crate) fn inspect(
    repo: &gix::Repository,
    ctx: &GitSubprocessContext,
    remote: &RemoteName,
    expr: &GitFetchRefExpression,
    state: &ShallowState,
    callback: &mut dyn GitSubprocessCallback,
) -> Result<Inspection, GitSubprocessError> {
    let mut command = ctx.create_command();
    command.args(["ls-remote", "--", remote.as_str()]);
    let listing = output(command)?;
    let mut refs = BTreeMap::new();
    let mut peeled = BTreeMap::new();
    for line in listing.lines() {
        let line = std::str::from_utf8(line).map_err(error)?;
        let Some((oid, name)) = line.split_once('\t') else {
            continue;
        };
        let oid = gix::ObjectId::from_hex(oid.as_bytes()).map_err(error)?;
        if let Some(name) = name.strip_suffix("^{}") {
            peeled.insert(name.to_owned(), oid);
        } else if name.starts_with("refs/heads/") || name.starts_with("refs/tags/") {
            refs.insert(name.to_owned(), oid);
        }
    }
    let bookmarks = expr.bookmark.to_matcher();
    let tags = expr.tag.to_matcher();
    let selected: Vec<_> = refs
        .iter()
        .filter(|(name, _)| {
            name.strip_prefix("refs/heads/")
                .is_some_and(|name| bookmarks.is_match(name))
                || name
                    .strip_prefix("refs/tags/")
                    .is_some_and(|name| tags.is_match(name))
        })
        .collect();
    // Only branch tips are known to be commits before seeing their objects.
    // An opaque tag target may itself be a blob, which Git's filter would send
    // as an explicitly wanted object. Inspect branch metadata first, then use
    // that graph (and local commits) to verify tag targets without that risk.
    let temp = temporary_directory().map_err(error)?;
    let metadata_path = temp.path().join("repo");
    gix::ThreadSafeRepository::init_opts(
        &metadata_path,
        gix::create::Kind::Bare,
        gix::create::Options {
            object_hash: Some(repo.object_hash()),
            ..Default::default()
        },
        gix::open::Options::default(),
    )
    .map_err(error)?;
    let mut metadata = None;
    let mut budget = 32 * 1024 * 1024;
    'phases: for inspect_tags in [false, true] {
        let unresolved_tags = selected.iter().any(|(name, oid)| {
            name.starts_with("refs/tags/")
                && matches!(
                    check_dependencies(
                        repo,
                        metadata.as_ref(),
                        *peeled.get(*name).unwrap_or(oid),
                        &state.discarded
                    ),
                    Err("cannot verify dependencies using commit metadata")
                )
        });
        if inspect_tags && !unresolved_tags {
            break;
        }
        let mut wants: Vec<_> = refs
            .iter()
            .filter(|(name, oid)| {
                name.starts_with("refs/heads/")
                    && (inspect_tags
                        || name
                            .strip_prefix("refs/heads/")
                            .is_some_and(|name| bookmarks.is_match(name)))
                    && repo.find_commit(**oid).is_err()
                    && !state
                        .discarded
                        .contains(&CommitId::from_bytes(oid.as_bytes()))
            })
            .map(|(_, oid)| *oid)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for depth in [32, 128, 512, 2048, 8192] {
            if !inspect_tags {
                wants.retain(|oid| {
                    matches!(
                        check_dependencies(repo, metadata.as_ref(), *oid, &state.discarded),
                        Err("cannot verify dependencies using commit metadata")
                    )
                });
            }
            if wants.is_empty() {
                break;
            }
            let received = match receive_metadata(
                repo,
                remote,
                ctx,
                &wants,
                &temp.path().join("metadata.pack"),
                depth,
                &mut budget,
            ) {
                Ok(received) => received,
                Err(err) => {
                    callback
                        .local_sideband(
                            format!(
                                "Cannot inspect commit metadata from {}: {err}",
                                remote.as_str()
                            )
                            .as_bytes(),
                            Some(GitSidebandLineTerminator::Lf),
                        )
                        .map_err(error)?;
                    break 'phases;
                }
            };
            if !received {
                break 'phases;
            }
            let mut command = ctx.at_git_dir(metadata_path.clone()).create_command();
            command.args(["index-pack", "--stdin"]).stdin(Stdio::from(
                fs::File::open(temp.path().join("metadata.pack")).map_err(error)?,
            ));
            output(command)?;
            metadata = Some(gix::open(&metadata_path).map_err(error)?);
            if selected
                .iter()
                .filter(|(name, _)| inspect_tags || name.starts_with("refs/heads/"))
                .all(|(name, oid)| {
                    let target = peeled.get(*name).unwrap_or(oid);
                    !matches!(
                        check_dependencies(repo, metadata.as_ref(), *target, &state.discarded),
                        Err("cannot verify dependencies using commit metadata")
                    )
                })
            {
                break;
            }
        }
    }
    let mut accepted = Vec::new();
    let mut skipped = BTreeMap::<&str, Vec<&str>>::new();
    for (name, oid) in &selected {
        let target = peeled.get(*name).unwrap_or(oid);
        if let Err(reason) = check_dependencies(repo, metadata.as_ref(), *target, &state.discarded)
        {
            skipped.entry(reason).or_default().push(name.as_str());
            continue;
        }
        accepted.push(InspectedRef {
            source: (*name).clone(),
            oid: oid.to_string(),
        });
    }
    for (reason, names) in skipped {
        let detail = if selected.len() == 1 {
            format!(": {}", names[0])
        } else {
            String::new()
        };
        callback
            .local_sideband(
                format!(
                    "Skipped {} refs@{}{}: {}; retained existing local targets.",
                    names.len(),
                    remote.as_str(),
                    detail,
                    reason
                )
                .as_bytes(),
                Some(GitSidebandLineTerminator::Lf),
            )
            .map_err(error)?;
    }
    Ok(Inspection {
        accepted,
        advertised: refs.into_keys().collect(),
    })
}

fn check_dependencies(
    local: &gix::Repository,
    metadata: Option<&gix::Repository>,
    target: gix::ObjectId,
    discarded: &BTreeSet<CommitId>,
) -> Result<(), &'static str> {
    let mut pending = vec![target];
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        if discarded.contains(&CommitId::from_bytes(id.as_bytes())) {
            return Err("depends on discarded history");
        }
        if local.find_commit(id).is_ok() {
            // Locally retained commits, including shallow boundaries, are
            // complete snapshots and intentional graph traversal endpoints.
            continue;
        }
        let commit = metadata
            .and_then(|repo| repo.find_commit(id).ok())
            .ok_or("cannot verify dependencies using commit metadata")?;
        pending.extend(commit.parent_ids().map(|id| id.detach()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use testutils::git;

    use super::*;

    #[test]
    fn checks_every_merge_parent_and_stops_at_retained_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let local = git::init_bare(dir.path().join("local"));
        let metadata = git::init_bare(dir.path().join("metadata"));
        let old = git::add_commit(&metadata, "refs/heads/old", "file", b"old", "old", &[]);
        let boundary = git::add_commit(
            &metadata,
            "refs/heads/main",
            "file",
            b"kept",
            "boundary",
            &[old.commit_id],
        );
        // Copy only the boundary commit: dependency inspection must not attempt
        // to cross the existing local shallow boundary into discarded history.
        let object = metadata.find_commit(boundary.commit_id).unwrap();
        local
            .write_object(&object.decode().unwrap().to_owned().unwrap())
            .unwrap();
        let safe = git::add_commit(
            &metadata,
            "refs/heads/main",
            "file",
            b"new",
            "safe",
            &[boundary.commit_id],
        );
        let unsafe_merge = git::add_commit(
            &metadata,
            "refs/heads/merge",
            "file",
            b"merge",
            "merge",
            &[safe.commit_id, old.commit_id],
        );
        let discarded = BTreeSet::from([CommitId::from_bytes(old.commit_id.as_bytes())]);
        assert_eq!(
            check_dependencies(&local, Some(&metadata), safe.commit_id, &discarded),
            Ok(())
        );
        assert_eq!(
            check_dependencies(&local, Some(&metadata), unsafe_merge.commit_id, &discarded),
            Err("depends on discarded history")
        );
        assert_eq!(
            check_dependencies(&local, None, safe.commit_id, &discarded),
            Err("cannot verify dependencies using commit metadata")
        );
        assert_eq!(
            check_dependencies(&local, None, boundary.commit_id, &discarded),
            Ok(())
        );
    }
}
