//! Persisted Git history completeness and shallow-boundary projection.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;

use jj_core::backend::BackendError;
use jj_core::backend::BackendResult;
use jj_core::backend::CommitId;
use jj_core::object_id::ObjectId as _;
use serde::Deserialize;
use serde::Serialize;

/// Published parent-edge projection. Removed OIDs belong only to maintenance intent.
pub const HISTORY_FORMAT: &[u8] = b"graph-only-v1";

/// Repository-wide projection of currently unavailable parent edges.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShallowState {
    /// Version two records independently missing parent edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<HistoryGraph>,
}

/// Authoritative missing edges; Git's shallow file is only a conservative view.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryGraph {
    /// Persisted format version. Only version two is supported.
    pub version: u32,
    /// Changes whenever the effective parent graph changes.
    pub generation: u64,
    /// Original parent IDs omitted from each child's locally traversable graph.
    pub missing: BTreeMap<String, BTreeSet<String>>,
    /// Boundaries introduced by native Git rather than a KK history operation.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub native: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRecord {
    #[serde(default, rename = "discarded")]
    _legacy_discarded: serde::de::IgnoredAny,
    #[serde(default)]
    graph: Option<HistoryGraph>,
}

impl<'de> Deserialize<'de> for ShallowState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let record = HistoryRecord::deserialize(deserializer)?;
        if let Some(graph) = &record.graph {
            graph.validate().map_err(serde::de::Error::custom)?;
        }
        Ok(Self {
            graph: record.graph,
        })
    }
}

impl HistoryGraph {
    /// Backend marker intentionally unrecognized by older binaries.
    pub const STORE_TYPE: &str = "git-partial-history-v2";

    /// Checks identities before any graph is exposed to consumers.
    pub fn validate(&self) -> io::Result<()> {
        if self.version != 2 {
            return Err(io::Error::other("Unsupported partial history version"));
        }
        if self.native.iter().any(|id| !self.missing.contains_key(id)) {
            return Err(io::Error::other("Invalid native shallow boundary"));
        }
        for (child, parents) in &self.missing {
            let child_id = CommitId::try_from_hex(child)
                .filter(|id| matches!(id.as_bytes().len(), 20 | 32))
                .ok_or_else(|| io::Error::other("Invalid partial history child"))?;
            if child_id.hex() != *child || child_id.as_bytes().iter().all(|byte| *byte == 0) {
                return Err(io::Error::other("Invalid partial history child"));
            }
            if parents.is_empty() {
                return Err(io::Error::other("Empty partial history boundary"));
            }
            for parent in parents {
                let id = CommitId::try_from_hex(parent)
                    .filter(|id| id.as_bytes().len() == child_id.as_bytes().len())
                    .ok_or_else(|| io::Error::other("Invalid partial history parent"))?;
                if id.hex() != *parent || id.as_bytes().iter().all(|byte| *byte == 0) {
                    return Err(io::Error::other("Invalid partial history parent"));
                }
                if id == child_id {
                    return Err(io::Error::other("Self-referencing partial history edge"));
                }
            }
        }
        Ok(())
    }
}

impl ShallowState {
    /// Reads the record. An absent record leaves ordinary shallow clones unaffected.
    pub fn load(repo_path: &Path) -> io::Result<Self> {
        match fs::read(repo_path.join("shallow-state")) {
            Ok(bytes) => {
                let state: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
                if let Some(graph) = &state.graph {
                    graph.validate()?;
                }
                Ok(state)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Atomically persists the record before any corresponding objects are deleted.
    pub fn save(&self, repo_path: &Path) -> io::Result<()> {
        if let Some(graph) = &self.graph {
            graph.validate()?;
            atomic_write(
                &repo_path.join("store/type"),
                HistoryGraph::STORE_TYPE.as_bytes(),
            )?;
        }
        atomic_write(&repo_path.join("shallow-state"), &serde_json::to_vec(self)?)
    }

    /// Reconciles an explicit unshallow fetch with the current native boundaries.
    ///
    /// Only history reachable from retained boundaries or Git references is
    /// admitted. Incidental objects outside that history do not restore edges.
    pub fn reconcile_native_history(
        &mut self,
        backend: &crate::git_backend::GitBackend,
    ) -> BackendResult<bool> {
        self.reconcile_with_heads(backend, None)
    }

    /// Includes the pre-fetch heads when a dated native fetch cuts a new merge.
    pub fn reconcile_with_heads(
        &mut self,
        backend: &crate::git_backend::GitBackend,
        heads: Option<&BTreeSet<CommitId>>,
    ) -> BackendResult<bool> {
        if self.graph.is_none() && heads.is_none() {
            return Ok(false);
        }
        let git = backend.git_repo();
        let boundaries: BTreeSet<_> = backend.shallow_boundary_ids()?.into_iter().collect();
        let empty = HistoryGraph::default();
        let graph = self.graph.as_ref().unwrap_or(&empty);
        if graph.missing.is_empty() && boundaries.is_empty() {
            return Ok(false);
        }
        let mut pending: Vec<_> = graph
            .missing
            .keys()
            .map(|id| CommitId::try_from_hex(id).unwrap())
            .collect();
        pending.extend(heads.into_iter().flatten().cloned());
        let references = git
            .references()
            .map_err(|err| BackendError::Other(err.into()))?;
        for reference in references
            .all()
            .map_err(|err| BackendError::Other(err.into()))?
        {
            let mut reference = reference.map_err(|err| BackendError::Other(err.into()))?;
            if let Ok(commit) = reference.peel_to_commit() {
                pending.push(CommitId::from_bytes(commit.id.as_bytes()));
            }
        }
        let mut retained = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !retained.insert(id.clone()) {
                continue;
            }
            let commit = git
                .find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                .map_err(|err| BackendError::Other(err.into()))?;
            let missing = graph.missing.get(&id.hex());
            for parent in commit.parent_ids() {
                let parent = CommitId::from_bytes(parent.as_bytes());
                // Native Git cuts every parent at a boundary. Preserve the
                // independently known parents of an existing partial merge.
                if !boundaries.contains(&id)
                    || missing.is_some_and(|missing| !missing.contains(&parent.hex()))
                {
                    pending.push(parent);
                }
            }
        }
        if self.graph.is_none() {
            // Native Git is sufficient unless a boundary has both a retained and
            // an unavailable parent. Avoid upgrading ordinary shallow clones.
            let mut partial = false;
            for id in boundaries.intersection(&retained) {
                let raw = git
                    .find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                    .map_err(|err| BackendError::Other(err.into()))?;
                let known = raw
                    .parent_ids()
                    .filter(|p| retained.contains(&CommitId::from_bytes(p.as_bytes())))
                    .count();
                if known != 0 && known < raw.parent_ids().count() {
                    partial = true;
                    break;
                }
            }
            if !partial {
                return Ok(false);
            }
        }
        backend.validate_snapshots(&retained)?;
        let previous = graph.missing.clone();
        self.set_retained(&git, &retained)?;
        Ok(self.graph.as_ref().unwrap().missing != previous)
    }

    /// Derives missing edges solely from validated retained snapshots.
    pub fn set_retained(
        &mut self,
        git: &gix::Repository,
        retained: &BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        self.set_retained_cancellable(git, retained, || Ok(()))
    }

    /// Derives missing edges with a cancellation check between snapshots.
    pub fn set_retained_cancellable(
        &mut self,
        git: &gix::Repository,
        retained: &BTreeSet<CommitId>,
        check: impl Fn() -> BackendResult<()>,
    ) -> BackendResult<()> {
        let mut missing = BTreeMap::new();
        for id in retained {
            check()?;
            let raw = git
                .find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                .map_err(|err| BackendError::Other(err.into()))?;
            let parents: BTreeSet<_> = raw
                .parent_ids()
                .map(|id| CommitId::from_bytes(id.as_bytes()))
                .filter(|parent| !retained.contains(parent))
                .map(|id| id.hex())
                .collect();
            if !parents.is_empty() {
                missing.insert(id.hex(), parents);
            }
        }
        self.replace_missing(git, missing)
    }

    /// Update the projection after validating only incoming snapshots and old cuts.
    pub fn replace_missing(
        &mut self,
        git: &gix::Repository,
        missing: BTreeMap<String, BTreeSet<String>>,
    ) -> BackendResult<()> {
        let native = git
            .shallow_commits()
            .map_err(|err| BackendError::Other(err.into()))?
            .into_iter()
            .flat_map(|ids| ids.iter().map(ToString::to_string).collect::<Vec<_>>())
            .filter(|id| {
                missing.contains_key(id)
                    && self.graph.as_ref().is_none_or(|graph| {
                        graph.native.contains(id) || !graph.missing.contains_key(id)
                    })
            })
            .collect();
        let generation = match &self.graph {
            None => 1,
            Some(graph) if graph.missing == missing => graph.generation,
            Some(graph) => graph
                .generation
                .checked_add(1)
                .ok_or_else(|| BackendError::Other("History generation overflow".into()))?,
        };
        self.graph = Some(HistoryGraph {
            version: 2,
            generation,
            missing,
            native,
        });
        Ok(())
    }

    /// Writes the conservative Git projection after the state is journaled.
    pub fn write_git_boundaries(&self, git_path: &Path) -> io::Result<()> {
        if let Some(graph) = &self.graph {
            if graph.missing.is_empty() {
                return match fs::remove_file(git_path.join("shallow")) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(err),
                };
            }
            let contents = graph.missing.keys().cloned().collect::<Vec<_>>().join("\n") + "\n";
            atomic_write(&git_path.join("shallow"), contents.as_bytes())?;
        }
        Ok(())
    }
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent directory"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Serde adapter for validated sets of commit IDs.
pub mod commit_ids {
    use std::collections::BTreeSet;

    use jj_core::backend::CommitId;
    use jj_core::object_id::ObjectId as _;
    use serde::Deserialize as _;
    use serde::Serialize as _;

    /// Serializes commit IDs as hexadecimal strings.
    pub fn serialize<S: serde::Serializer>(
        ids: &BTreeSet<CommitId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ids.iter()
            .map(|id| id.hex())
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
    /// Deserializes and validates commit IDs.
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeSet<CommitId>, D::Error> {
        Vec::<String>::deserialize(deserializer)?
            .into_iter()
            .map(|s| {
                CommitId::try_from_hex(&s)
                    .filter(|id| matches!(id.as_bytes().len(), 20 | 32))
                    .ok_or_else(|| serde::de::Error::custom("invalid shallow commit ID"))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_backend::GitBackend;

    #[test]
    fn legacy_discard_history_is_ignored_and_never_serialized() -> io::Result<()> {
        let state: ShallowState =
            serde_json::from_str(r#"{"discarded":["old-id",42],"graph":null}"#)?;
        assert!(state.graph.is_none());
        assert_eq!(serde_json::to_value(state)?, serde_json::json!({}));
        assert!(
            serde_json::from_str::<ShallowState>(
                r#"{"graph":{"version":99,"generation":0,"missing":{}}}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<ShallowState>(r#"{"unexpected":true}"#).is_err());
        Ok(())
    }

    #[test]
    fn graph_and_full_accessors_share_a_consistent_snapshot() -> crate::tests::TestResult {
        let settings = crate::git_backend::GitBackendSettings {
            git_executable: "git".into(),
            write_change_id_header: false,
            user_name: "Someone".into(),
            user_email: "someone@example.com".into(),
        };
        for full_first in [false, true] {
            let temp = crate::tests::new_temp_dir();
            let store = temp.path().join("store");
            fs::create_dir(&store)?;
            drop(GitBackend::init_internal(
                &settings,
                &store,
                gix::hash::Kind::Sha1,
            )?);
            let mut state = ShallowState {
                graph: Some(HistoryGraph {
                    version: 2,
                    native: Default::default(),
                    generation: 1,
                    missing: BTreeMap::new(),
                }),
            };
            state.save(temp.path())?;
            let backend = GitBackend::load(&settings, &store)?;
            if full_first {
                backend.history_state()?;
            } else {
                backend.history_graph()?;
            }
            state.graph.as_mut().unwrap().generation = 2;
            state.save(temp.path())?;
            assert_eq!(backend.history_graph()?.unwrap().generation, 1);
            let fresh = GitBackend::load(&settings, &store)?;
            assert_eq!(fresh.history_graph()?.unwrap().generation, 2);
        }
        Ok(())
    }
}
