// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Relocate native references, retaining external back-reference payloads locally.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use gix::bstr::ByteSlice as _;
use jj_local_util::file_util::{FileIdentity, path_from_bytes, path_to_bytes};
use jj_local_util::metadata::Identity;
use serde::{Deserialize, Serialize};

use super::external_objects::ObjectMirror;
use super::registration::ModuleTransfer;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rewrite {
    path: Vec<u8>,
    parent_identity: Identity,
    before: Vec<u8>,
    after: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectLink {
    path: Vec<u8>,
    parent_identity: Identity,
    before: Vec<u8>,
    after: Vec<u8>,
}

/// A journaled set of expected-old-or-final changes applied after all moves.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLinks {
    rewrites: Vec<Rewrite>,
    mirrors: Vec<ObjectMirror>,
    object_links: Vec<ObjectLink>,
}

struct AlternateNode {
    before: Option<Vec<u8>>,
    edges: Vec<PathBuf>,
}

impl NativeLinks {
    pub(super) fn retain_mirrors(&mut self) {
        for mirror in &mut self.mirrors {
            mirror.retain();
        }
    }

    /// Mappings are original -> final directories, including native stores and
    /// retired metadata. The most specific directory wins for nested stores.
    pub fn prepare(
        modules: &[ModuleTransfer],
        mappings: &[(PathBuf, PathBuf)],
        repository: &Path,
    ) -> io::Result<Self> {
        let mut rewrites = Vec::new();
        let mut seen = BTreeSet::new();
        let mut objects = Vec::new();
        let mut graph = BTreeMap::new();
        let mut object_links = Vec::new();
        for module in modules {
            let git = module.source_store.join("git");
            let object_path = git.join("objects");
            if fs::symlink_metadata(&object_path)?.file_type().is_symlink() {
                object_links.push((
                    object_path.clone(),
                    fs::read_link(&object_path)?,
                    fs::canonicalize(&object_path)?,
                ));
            }
            objects.push(object_path);
            let repo = gix::open(&git).map_err(io::Error::other)?;
            let config = repo.config_snapshot();
            let configured = config.string("lfs.storage");
            let storage = match &configured {
                Some(storage) => git.join(path_from_bytes(storage).map_err(io::Error::other)?),
                None => git.join("lfs"),
            };
            let storage = canonical_with_missing_suffix(&storage)?;
            if configured.is_some() || storage != git.join("lfs") {
                let target = relocate(&storage, mappings);
                let config_path = git.join("config");
                let before = read_regular(&config_path)?;
                let mut config =
                    gix::config::File::try_from(before.as_bstr()).map_err(io::Error::other)?;
                // Append after include sections so the effective selected
                // storage remains the same even when inherited config is used.
                config
                    .new_section("lfs", None)
                    .map_err(io::Error::other)?
                    .push("storage", path_to_bytes(&target).map_err(io::Error::other)?)
                    .map_err(io::Error::other)?;
                rewrites.push(rewrite(
                    &config_path,
                    before,
                    config.to_bstring().to_vec(),
                    mappings,
                )?);
            }
        }
        while let Some(directory) = objects.pop() {
            let directory = fs::canonicalize(directory)?;
            if !seen.insert(directory.clone()) {
                continue;
            }
            let path = directory.join("info/alternates");
            let before = match read_regular(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    graph.insert(
                        directory,
                        AlternateNode {
                            before: None,
                            edges: Vec::new(),
                        },
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut edges = Vec::new();
            for alternate in gix::odb::alternate::parse(&before).map_err(io::Error::other)? {
                let original = fs::canonicalize(directory.join(alternate))?;
                objects.push(original.clone());
                edges.push(original);
            }
            graph.insert(
                directory,
                AlternateNode {
                    before: Some(before),
                    edges,
                },
            );
        }
        let mut affected: BTreeSet<_> = graph
            .keys()
            .filter(|path| relocate(path, mappings) != **path)
            .cloned()
            .collect();
        loop {
            let previous = affected.len();
            for (path, node) in &graph {
                if node.edges.iter().any(|edge| affected.contains(edge)) {
                    affected.insert(path.clone());
                }
            }
            if affected.len() == previous {
                break;
            }
        }
        let mut mirror_nodes = BTreeMap::new();
        let mut mirrored_paths = BTreeMap::new();
        for path in affected
            .iter()
            .filter(|path| relocate(path, mappings) == **path)
        {
            let mirror = ObjectMirror::prepare(path, repository)?;
            mirrored_paths.insert(path.clone(), mirror.path()?);
            mirror_nodes.insert(path.clone(), mirror);
        }
        for (source, mirror) in &mirror_nodes {
            let mut bytes = Vec::new();
            for edge in &graph[source].edges {
                let target = mirrored_paths
                    .get(edge)
                    .cloned()
                    .unwrap_or_else(|| relocate(edge, mappings));
                append_alternate(&mut bytes, &target)?;
            }
            mirror.set_alternates(&bytes)?;
        }
        let object_links = object_links
            .into_iter()
            .map(|(path, before, original)| {
                let target = mirrored_paths
                    .get(&original)
                    .cloned()
                    .unwrap_or_else(|| relocate(&original, mappings));
                Ok(ObjectLink {
                    path: path_to_bytes(&relocate(&path, mappings))
                        .map_err(io::Error::other)?
                        .to_vec(),
                    parent_identity: FileIdentity::from_symlink_path(path.parent().unwrap())?
                        .persistent_id()?,
                    before: path_to_bytes(&before).map_err(io::Error::other)?.to_vec(),
                    after: path_to_bytes(&target).map_err(io::Error::other)?.to_vec(),
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        for (directory, node) in &graph {
            let Some(before) = &node.before else { continue };
            if relocate(directory, mappings) == *directory {
                continue;
            }
            let mut pending = node.edges.clone();
            let mut visited = BTreeSet::from([directory.clone()]);
            let mut targets = BTreeSet::new();
            while let Some(edge) = pending.pop() {
                if !visited.insert(edge.clone()) {
                    continue;
                }
                if let Some(mirror) = mirrored_paths.get(&edge) {
                    targets.insert(mirror.clone());
                    pending.extend(graph[&edge].edges.iter().cloned());
                } else {
                    targets.insert(relocate(&edge, mappings));
                }
            }
            let mut after = Vec::new();
            for target in targets {
                after.extend_from_slice(&gix::quote::ansi_c::quote(
                    path_to_bytes(&target).map_err(io::Error::other)?.as_bstr(),
                ));
                after.push(b'\n');
            }
            rewrites.push(rewrite(
                &directory.join("info/alternates"),
                before.clone(),
                after,
                mappings,
            )?);
        }
        Ok(Self {
            rewrites,
            mirrors: mirror_nodes.into_values().collect(),
            object_links,
        })
    }

    /// Rebind owned references after relocation; external files remain unchanged.
    pub fn apply(&self, repository: &Path) -> io::Result<()> {
        for mirror in &self.mirrors {
            mirror.path()?;
        }
        for link in &self.object_links {
            let path = path_from_bytes(&link.path).map_err(io::Error::other)?;
            let parent = path
                .parent()
                .ok_or_else(|| invalid("Missing object locator parent"))?;
            let current = fs::read_link(path)?;
            if fs::canonicalize(parent)? != parent
                || FileIdentity::from_symlink_path(parent)?.persistent_id()? != link.parent_identity
                || (path_to_bytes(&current).map_err(io::Error::other)? != link.before
                    && path_to_bytes(&current).map_err(io::Error::other)? != link.after)
            {
                return Err(invalid("Native object locator changed"));
            }
        }
        for entry in &self.rewrites {
            let path = path_from_bytes(&entry.path).map_err(io::Error::other)?;
            let parent = path
                .parent()
                .ok_or_else(|| invalid("Missing native reference parent"))?;
            if fs::canonicalize(parent)? != parent
                || FileIdentity::from_symlink_path(parent)?.persistent_id()?
                    != entry.parent_identity
            {
                return Err(invalid("Native reference directory changed"));
            }
            let current = read_regular(path)?;
            if current != entry.before && current != entry.after {
                return Err(invalid("Native storage reference changed"));
            }
        }
        for entry in &self.rewrites {
            let path = path_from_bytes(&entry.path).map_err(io::Error::other)?;
            if read_regular(path)? != entry.after {
                let mut temporary = tempfile::NamedTempFile::new_in(repository)?;
                temporary.write_all(&entry.after)?;
                temporary.as_file().sync_all()?;
                temporary.persist(path).map_err(|error| error.error)?;
            }
            #[cfg(unix)]
            fs::File::open(path.parent().unwrap())?.sync_all()?;
        }
        for link in &self.object_links {
            let path = path_from_bytes(&link.path).map_err(io::Error::other)?;
            let target = path_from_bytes(&link.after).map_err(io::Error::other)?;
            if fs::read_link(path)? != target {
                let temporary = tempfile::tempdir_in(repository)?;
                let staged = temporary.path().join("objects");
                #[cfg(unix)]
                std::os::unix::fs::symlink(target, &staged)?;
                #[cfg(windows)]
                std::os::windows::fs::symlink_dir(target, &staged)?;
                fs::rename(&staged, path)?;
            }
            #[cfg(unix)]
            fs::File::open(path.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }
}

fn append_alternate(bytes: &mut Vec<u8>, path: &Path) -> io::Result<()> {
    bytes.extend_from_slice(&gix::quote::ansi_c::quote(
        path_to_bytes(path).map_err(io::Error::other)?.as_bstr(),
    ));
    bytes.push(b'\n');
    Ok(())
}

fn rewrite(
    path: &Path,
    before: Vec<u8>,
    after: Vec<u8>,
    mappings: &[(PathBuf, PathBuf)],
) -> io::Result<Rewrite> {
    let target = relocate(path, mappings);
    if target == path {
        return Err(invalid("Native reference is outside the relocation"));
    }
    Ok(Rewrite {
        path: path_to_bytes(&target).map_err(io::Error::other)?.to_vec(),
        parent_identity: FileIdentity::from_symlink_path(path.parent().unwrap())?
            .persistent_id()?,
        before,
        after,
    })
}

fn relocate(path: &Path, mappings: &[(PathBuf, PathBuf)]) -> PathBuf {
    mappings
        .iter()
        .filter_map(|(from, to)| {
            path.strip_prefix(from)
                .ok()
                .map(|suffix| (from.components().count(), to.join(suffix)))
        })
        .max_by_key(|(length, _)| *length)
        .map(|(_, path)| path)
        .unwrap_or_else(|| path.to_owned())
}

fn canonical_with_missing_suffix(path: &Path) -> io::Result<PathBuf> {
    let mut suffix = Vec::new();
    let mut current = path;
    loop {
        match fs::canonicalize(current) {
            Ok(mut canonical) => {
                for component in suffix.into_iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                suffix.push(
                    current
                        .file_name()
                        .ok_or_else(|| invalid("Invalid storage path"))?,
                );
                current = current
                    .parent()
                    .ok_or_else(|| invalid("Missing storage parent"))?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("Native storage reference is not a regular file"));
    }
    fs::read(path)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submodule::managed::ManagedModule;

    #[cfg(unix)]
    #[test]
    fn object_directory_symlinks_follow_internal_external_and_back_reference_targets()
    -> testutils::TestResult {
        for scenario in 0..3 {
            let directory = testutils::new_temp_dir();
            let source = directory.path().join("source");
            let destination = directory.path().join("destination");
            let archive = destination.join("archive");
            fs::create_dir(&source)?;
            fs::create_dir(&destination)?;
            let mut modules = Vec::new();
            let mut ids = Vec::new();
            for (id, name) in [(1, "a"), (2, "b")] {
                let store = source.join(name);
                fs::create_dir(&store)?;
                let repo = gix::init_bare(store.join("git"))?;
                ids.push(repo.write_blob([id])?.detach());
                fs::create_dir_all(store.join("git/objects/info"))?;
                modules.push(ModuleTransfer {
                    source: [id; 16],
                    source_store: store,
                    destination: ManagedModule {
                        id: [id + 10; 16],
                        parent: [0; 16],
                        name: name.into(),
                        url: "native".into(),
                        git_store: name.into(),
                    },
                });
            }
            let shared = if scenario == 0 {
                source.join("shared-objects")
            } else {
                directory.path().join("external-objects")
            };
            let git = source.join("a/git");
            fs::rename(git.join("objects"), &shared)?;
            let link_target = if scenario == 0 {
                shared.clone()
            } else {
                crate::file_util::relative_path(&git, &shared)
            };
            std::os::unix::fs::symlink(&link_target, git.join("objects"))?;
            let back_reference = path_to_bytes(&source.join("b/git/objects"))?.to_vec();
            if scenario == 2 {
                fs::write(shared.join("info/alternates"), &back_reference)?;
            }
            let mappings = vec![
                (source.clone(), archive.clone()),
                (source.join("a"), destination.join("a")),
                (source.join("b"), destination.join("b")),
            ];
            let mut links = NativeLinks::prepare(&modules, &mappings, &destination)?;
            let bytes = serde_json::to_vec(&links)?;
            links.retain_mirrors();
            drop(links);
            let links: NativeLinks = serde_json::from_slice(&bytes)?;
            fs::rename(source.join("a"), destination.join("a"))?;
            fs::rename(source.join("b"), destination.join("b"))?;
            fs::rename(&source, &archive)?;
            links.apply(&destination)?;
            links.apply(&destination)?;
            let repo = gix::open(destination.join("a/git"))?;
            assert_eq!(repo.find_object(ids[0])?.data, [1]);
            if scenario == 2 {
                assert_eq!(repo.find_object(ids[1])?.data, [2]);
                assert_eq!(fs::read(shared.join("info/alternates"))?, back_reference);
            }
        }
        Ok(())
    }

    #[test]
    fn references_follow_moved_stores_and_retired_shared_payloads() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        let archive = destination.join("archive");
        let external = directory.path().join("external\npool");
        fs::create_dir_all(&source)?;
        fs::create_dir(&destination)?;
        drop(gix::init_bare(&external)?);
        let mut modules = Vec::new();
        for (id, name) in [(1, "a"), (2, "b")] {
            let store = source.join(name);
            fs::create_dir(&store)?;
            drop(gix::init_bare(store.join("git"))?);
            fs::create_dir_all(store.join("git/objects/info"))?;
            modules.push(ModuleTransfer {
                source: [id; 16],
                source_store: store,
                destination: ManagedModule {
                    id: [id + 10; 16],
                    parent: [0; 16],
                    name: name.into(),
                    url: "native".into(),
                    git_store: name.into(),
                },
            });
        }
        fs::create_dir(source.join("shared-lfs"))?;
        fs::write(source.join("shared-lfs/payload"), b"large contents")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(source.join("shared-lfs"), source.join("b/git/lfs"))?;
        let native_blob = gix::open(source.join("b/git"))?
            .write_blob(b"native object")?
            .detach();
        let external_blob = gix::open(&external)?
            .write_blob(b"external object")?
            .detach();
        fs::OpenOptions::new()
            .append(true)
            .open(source.join("a/git/config"))?
            .write_all(b"\n[lfs]\n storage = ../../shared-lfs\n[custom]\n keep = retained\n")?;
        fs::write(
            source.join("a/git/objects/info/alternates"),
            b"../../../b/git/objects\n",
        )?;
        let external_objects = external.join("objects");
        let mut external_line =
            gix::quote::ansi_c::quote(path_to_bytes(&external_objects)?.as_bstr()).to_vec();
        external_line.push(b'\n');
        fs::write(source.join("b/git/objects/info/alternates"), &external_line)?;
        let mappings = vec![
            (source.clone(), archive.clone()),
            (source.join("a"), destination.join("a")),
            (source.join("b"), destination.join("b")),
        ];
        let links = NativeLinks::prepare(&modules, &mappings, &destination)?;
        let links: NativeLinks = serde_json::from_slice(&serde_json::to_vec(&links)?)?;
        fs::rename(source.join("a"), destination.join("a"))?;
        fs::rename(source.join("b"), destination.join("b"))?;
        fs::rename(&source, &archive)?;
        let config_path = destination.join("a/git/config");
        let original = fs::read(&config_path)?;
        fs::write(&config_path, b"[foreign]\n keep=true\n")?;
        assert!(links.apply(&destination).is_err());
        assert_eq!(fs::read(&config_path)?, b"[foreign]\n keep=true\n");
        fs::write(&config_path, original)?;
        links.apply(&destination)?;
        links.apply(&destination)?;
        let repo = gix::open(destination.join("a/git"))?;
        assert_eq!(repo.find_object(native_blob)?.data, b"native object");
        assert_eq!(repo.find_object(external_blob)?.data, b"external object");
        let config = repo.config_snapshot();
        let storage = config.string("lfs.storage").unwrap();
        assert_eq!(path_from_bytes(&storage)?, archive.join("shared-lfs"));
        assert_eq!(
            config.string("custom.keep").unwrap().as_slice(),
            b"retained"
        );
        assert_eq!(
            fs::read(archive.join("shared-lfs/payload"))?,
            b"large contents"
        );
        assert_eq!(
            gix::odb::alternate::parse(&fs::read(
                destination.join("a/git/objects/info/alternates")
            )?)?,
            vec![destination.join("b/git/objects")]
        );
        assert_eq!(
            fs::read(destination.join("b/git/objects/info/alternates"))?,
            external_line
        );
        assert!(!external.join("objects/info/alternates").exists());
        #[cfg(unix)]
        {
            let repo = gix::open(destination.join("b/git"))?;
            let config = repo.config_snapshot();
            let storage = config.string("lfs.storage").unwrap();
            assert_eq!(
                fs::read(path_from_bytes(&storage)?.join("payload"))?,
                b"large contents"
            );
        }
        assert_eq!(
            canonical_with_missing_suffix(&archive.join("missing/payloads"))?,
            archive.join("missing/payloads")
        );
        Ok(())
    }

    #[test]
    fn external_back_reference_is_owned_without_editing_external_repository()
    -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let destination = directory.path().join("owner");
        fs::create_dir(&destination)?;
        let external = directory.path().join("external");
        let external_repo = gix::init_bare(&external)?;
        let external_blob = external_repo.write_blob(b"external retained")?.detach();
        fs::create_dir_all(external.join("objects/info"))?;
        let mut modules = Vec::new();
        let mut mappings = Vec::new();
        for (id, name) in [(1, "a"), (2, "b")] {
            let store = directory.path().join(name);
            fs::create_dir(&store)?;
            drop(gix::init_bare(store.join("git"))?);
            fs::create_dir_all(store.join("git/objects/info"))?;
            mappings.push((store.clone(), destination.join(name)));
            modules.push(ModuleTransfer {
                source: [id; 16],
                source_store: store,
                destination: ManagedModule {
                    id: [id + 10; 16],
                    parent: [0; 16],
                    name: name.into(),
                    url: "native".into(),
                    git_store: name.into(),
                },
            });
        }
        let b = &modules[1].source_store;
        let native_blob = gix::open(b.join("git"))?
            .write_blob(b"native retained")?
            .detach();
        fs::write(
            modules[0].source_store.join("git/objects/info/alternates"),
            path_to_bytes(&external.join("objects"))?,
        )?;
        let back_reference = path_to_bytes(&b.join("git/objects"))?.to_vec();
        fs::write(external.join("objects/info/alternates"), &back_reference)?;
        let links = NativeLinks::prepare(&modules, &mappings, &destination)?;
        assert_eq!(links.mirrors.len(), 1);
        let links: NativeLinks = serde_json::from_slice(&serde_json::to_vec(&links)?)?;
        for (from, to) in &mappings {
            fs::rename(from, to)?;
        }
        links.apply(&destination)?;
        links.apply(&destination)?;
        assert_eq!(
            fs::read(external.join("objects/info/alternates"))?,
            back_reference
        );
        // External GC may unlink its immutable object after the handoff; the
        // owner's hardlink or copy still has to serve the adopted worktree.
        let hex = external_blob.to_string();
        fs::remove_file(external.join("objects").join(&hex[..2]).join(&hex[2..]))?;
        let adopted = gix::open(destination.join("a/git"))?;
        assert_eq!(adopted.find_object(native_blob)?.data, b"native retained");
        assert_eq!(
            adopted.find_object(external_blob)?.data,
            b"external retained"
        );
        Ok(())
    }
}
