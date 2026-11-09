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

use crate::git_backend::GitBackend;

/// Repository-wide record of history deliberately removed by this command.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShallowState {
    /// The union of commits removed by completed or recovering shallow operations.
    #[serde(with = "commit_ids")]
    pub discarded: BTreeSet<CommitId>,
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
}

/// A validated snapshot that defers constructing maintenance-only IDs.
pub(crate) struct HistoryView {
    pub(crate) graph: Option<HistoryGraph>,
    source: Option<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(rename = "ShallowState", deny_unknown_fields)]
struct GraphRecord {
    #[serde(rename = "discarded", deserialize_with = "commit_ids::validate_only")]
    _discarded: (),
    #[serde(default)]
    graph: Option<HistoryGraph>,
}

impl HistoryView {
    pub(crate) fn from_source(source: Option<Vec<u8>>) -> io::Result<Self> {
        let graph = source
            .as_ref()
            .map(|bytes| {
                let record: GraphRecord =
                    serde_json::from_slice(bytes).map_err(io::Error::other)?;
                if let Some(graph) = &record.graph {
                    graph.validate()?;
                }
                Ok::<_, io::Error>(record.graph)
            })
            .transpose()?
            .flatten();
        Ok(Self { graph, source })
    }

    pub(crate) fn load(repo_path: &Path) -> io::Result<Self> {
        match fs::read(repo_path.join("shallow-state")) {
            Ok(bytes) => Self::from_source(Some(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::from_source(None),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn full_state(&self) -> io::Result<ShallowState> {
        match &self.source {
            Some(bytes) => serde_json::from_slice(bytes).map_err(io::Error::other),
            None => Ok(ShallowState::default()),
        }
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

    /// Derives missing edges solely from validated retained snapshots.
    pub fn set_retained(
        &mut self,
        git: &gix::Repository,
        retained: &BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        let mut missing = BTreeMap::new();
        for id in retained {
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
        let generation = self
            .graph
            .as_ref()
            .map_or(1, |old| old.generation + u64::from(old.missing != missing));
        self.graph = Some(HistoryGraph {
            version: 2,
            generation,
            missing,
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

    /// Stops protecting commits whose complete snapshots have been restored.
    pub fn reconcile_restored(&mut self, backend: &GitBackend) -> BackendResult<bool> {
        let git_repo = backend.git_repo();
        let mut restored = BTreeSet::new();
        for id in &self.discarded {
            let oid = gix::ObjectId::from_bytes_or_panic(id.as_bytes());
            if git_repo
                .try_find_object(oid)
                .map_err(|err| jj_core::backend::BackendError::Other(err.into()))?
                .is_some()
            {
                restored.insert(id.clone());
            }
        }
        if restored.is_empty() {
            return Ok(false);
        }
        backend.validate_snapshots(&restored)?;
        self.discarded.retain(|id| !restored.contains(id));
        if self.graph.is_some() {
            let mut retained = restored.clone();
            let references = git_repo
                .references()
                .map_err(|err| BackendError::Other(err.into()))?;
            let mut pending: Vec<CommitId> = restored.into_iter().collect();
            for reference in references
                .all()
                .map_err(|err| BackendError::Other(err.into()))?
            {
                let mut reference = reference.map_err(|err| BackendError::Other(err.into()))?;
                if let Ok(commit) = reference.peel_to_commit() {
                    pending.push(CommitId::from_bytes(commit.id.as_bytes()));
                }
            }
            let mut seen = BTreeSet::new();
            while let Some(id) = pending.pop() {
                if !seen.insert(id.clone()) || self.discarded.contains(&id) {
                    continue;
                }
                let Ok(commit) =
                    git_repo.find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                else {
                    continue;
                };
                retained.insert(id);
                pending.extend(
                    commit
                        .parent_ids()
                        .map(|id| CommitId::from_bytes(id.as_bytes())),
                );
            }
            backend.validate_snapshots(&retained)?;
            self.set_retained(&git_repo, &retained)?;
        }

        Ok(true)
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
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

    /// Checks the same ID syntax as `deserialize` without retaining the IDs.
    pub(super) fn validate_only<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<(), D::Error> {
        struct ValidatedId;
        impl<'de> serde::Deserialize<'de> for ValidatedId {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct IdVisitor;
                impl serde::de::Visitor<'_> for IdVisitor {
                    type Value = ValidatedId;
                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("a string")
                    }
                    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        if matches!(value.len(), 40 | 64)
                            && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                        {
                            Ok(ValidatedId)
                        } else {
                            Err(E::custom("invalid shallow commit ID"))
                        }
                    }
                }
                deserializer.deserialize_str(IdVisitor)
            }
        }
        struct IdsVisitor;
        impl<'de> serde::de::Visitor<'de> for IdsVisitor {
            type Value = ();
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a sequence")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<(), A::Error> {
                while sequence.next_element::<ValidatedId>()?.is_some() {}
                Ok(())
            }
        }
        deserializer.deserialize_seq(IdsVisitor)
    }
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

    #[test]
    fn graph_view_preserves_validation_and_full_state() -> io::Result<()> {
        let temp = crate::tests::new_temp_dir();
        let valid_graph = serde_json::json!({"version": 2, "generation": 1, "missing": {("a".repeat(40)): ["b".repeat(40)]}});
        let inputs = [
            serde_json::json!({"discarded": []}),
            serde_json::json!({"discarded": ["A".repeat(40), "a".repeat(40), "0".repeat(64)], "graph": valid_graph}),
            serde_json::json!({"discarded": ["g".repeat(40)]}),
            serde_json::json!({"discarded": ["a".repeat(39)]}),
            serde_json::json!({"discarded": ["a".repeat(42)]}),
            serde_json::json!({"discarded": [1]}),
            serde_json::json!({"discarded": null}),
            serde_json::json!({}),
            serde_json::json!({"discarded": [], "unexpected": true}),
            serde_json::json!({"discarded": [], "graph": {"version": 3, "generation": 0, "missing": {}}}),
            serde_json::json!({"discarded": [], "graph": {"version": 2, "generation": 0, "missing": {("a".repeat(40)): ["a".repeat(40)]}}}),
        ];
        for input in inputs {
            fs::write(
                temp.path().join("shallow-state"),
                serde_json::to_vec(&input)?,
            )?;
            let full = ShallowState::load(temp.path());
            let view = HistoryView::load(temp.path());
            assert_eq!(full.is_ok(), view.is_ok(), "{input}");
            if let (Ok(full), Ok(view)) = (full, view) {
                assert_eq!(
                    serde_json::to_value(&full.graph)?,
                    serde_json::to_value(&view.graph)?
                );
                assert_eq!(
                    serde_json::to_value(full)?,
                    serde_json::to_value(view.full_state()?)?
                );
            }
        }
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
                discarded: BTreeSet::from([CommitId::try_from_hex("a".repeat(40)).unwrap()]),
                graph: Some(HistoryGraph {
                    version: 2,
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
            state.discarded.clear();
            state.save(temp.path())?;
            assert_eq!(backend.history_graph()?.unwrap().generation, 1);
            assert_eq!(backend.history_state()?.discarded.len(), 1);
            let fresh = GitBackend::load(&settings, &store)?;
            assert_eq!(fresh.history_graph()?.unwrap().generation, 2);
            assert!(fresh.history_state()?.discarded.is_empty());
        }
        Ok(())
    }
}
