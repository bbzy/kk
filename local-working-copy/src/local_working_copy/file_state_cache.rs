// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Optional fixed-layout views of transactional or legacy working-copy state.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::fs::Metadata;
use std::fs::{self};
use std::io::Read as _;
use std::io::Write as _;
use std::io::{self};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use prost::Message as _;
use rkyv::rancor::Error as ArchiveError;
use rkyv::util::AlignedVec;
use rkyv::with::InlineAsBox;

use super::FileStateEntries;
use super::FileStatesMap;
use super::SparseTreeState;
use crate::protos::local_working_copy as proto;

const MAGIC: &[u8; 8] = b"KKSTC004";
const PREFIX_LEN: usize = 16;
const MAX_HEADER_BYTES: usize = 1024 * 1024;
const ROW: usize = 48;
const NAME: &str = "tree_state.cache";
const SPARSE_NAME: &str = "tree_state.sparse";
const SPARSE_MAGIC: &[u8; 8] = b"KKSPC001";
const SPARSE_HEADER: usize = 72;
const DELTA_NAME: &str = "tree_state.delta";
const DELTA_MAGIC: &[u8; 8] = b"KKSTD002";
const MAX_DELTA_ROWS: usize = 1024;
const MAX_DELTA_BYTES: usize = 1024 * 1024;
pub(super) const MIN_FILES: usize = 1024;
// Each managed working copy would otherwise decode its owner's rows and
// repeat the full snapshot even after a successful validation. Keep the
// usual threshold for moving pending LFS data out of the durable record.
const MIN_MANAGED_FILES: usize = 128;
const MANAGED_SOURCE: &[u8; 8] = b"KKOWN001";

#[derive(Clone)]
pub(super) struct CachedFileStates {
    bytes: Arc<AlignedVec>,
    paths: Arc<String>,
    row_start: usize,
    count: usize,
    base_id: [u8; 16],
    base_pending_len: Option<usize>,
    changes: BTreeMap<usize, [u8; 32]>,
}

impl std::fmt::Debug for CachedFileStates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedFileStates")
            .field("count", &self.count)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Signature([u8; 56]);

impl Signature {
    pub(super) fn managed(collection: [u8; 16], token: [u8; 16]) -> Self {
        let mut bytes = [0; 56];
        bytes[..8].copy_from_slice(MANAGED_SOURCE);
        bytes[8..24].copy_from_slice(&collection);
        bytes[24..40].copy_from_slice(&token);
        Self(bytes)
    }
}

#[derive(rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
struct CacheHeader {
    source: [u8; 56],
    file_count: u64,
    body_len: u64,
    body_crc: u32,
    schema_crc: u32,
    pending_len: Option<u64>,
    snapshot_validated: bool,
    metadata: Vec<u8>,
}

#[derive(rkyv::Archive, rkyv::Serialize)]
struct CacheBody<'a> {
    #[rkyv(with = InlineAsBox)]
    rows: &'a [u8],
    #[rkyv(with = InlineAsBox)]
    paths: &'a str,
    #[rkyv(with = InlineAsBox)]
    pending: &'a [u8],
}

#[derive(rkyv::Archive, rkyv::Deserialize, rkyv::Serialize)]
struct Delta {
    source: [u8; 56],
    base_id: [u8; 16],
    snapshot_validated: bool,
    metadata: Vec<u8>,
    changes: Vec<(u64, [u8; 32])>,
}

struct BaseCache {
    header: CacheHeader,
    id: [u8; 16],
    file: File,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RebuiltBase {
    pub(super) source: Signature,
    id: [u8; 16],
    file_count: u64,
}

pub(super) fn signature(metadata: &Metadata) -> Option<Signature> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let values = [
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ];
        let mut result = [0; 56];
        for (field, value) in result.chunks_exact_mut(8).zip(values) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        Some(Signature(result))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

pub(super) fn source_signature(path: &Path) -> Option<Signature> {
    let metadata = fs::metadata(path).ok()?;
    let source = signature(&metadata)?;
    if let Some(revision) = super::state_db::revision(path).ok()? {
        let hash = jj_core::content_hash::blake2b_hash(&(source.0.to_vec(), revision));
        Some(Signature(hash[..56].try_into().unwrap()))
    } else {
        Some(source)
    }
}

#[cfg(feature = "watchman")]
pub(super) fn snapshot_proof(
    directory: &Path,
    source: Signature,
) -> Option<super::snapshot_preflight::SnapshotProof> {
    let file = File::open(directory.join("tree_state.snapshot")).ok()?;
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes).ok()?;
    if bytes.len() < 68
        || bytes.len() > 4096
        || &bytes[..8] != b"KKSNP002"
        || bytes[8..64] != source.0
        || crc32fast::hash(&bytes[..bytes.len() - 4]) != u32_at(&bytes, bytes.len() - 4)
    {
        return None;
    }
    serde_json::from_slice(&bytes[64..bytes.len() - 4]).ok()
}

#[cfg(feature = "watchman")]
pub(super) fn save_snapshot_proof(
    directory: &Path,
    source: Signature,
    proof: &super::snapshot_preflight::SnapshotProof,
) {
    let Ok(body) = serde_json::to_vec(proof) else {
        return;
    };
    let mut bytes = b"KKSNP002".to_vec();
    bytes.extend(source.0);
    bytes.extend(body);
    bytes.extend(crc32fast::hash(&bytes).to_le_bytes());
    if fs::read(directory.join("tree_state.snapshot"))
        .ok()
        .as_deref()
        == Some(bytes.as_slice())
    {
        return;
    }
    if let Err(err) = write_named_cache(directory, "tree_state.snapshot", &bytes) {
        tracing::debug!(%err, "could not cache snapshot proof");
    }
}

// The boundary is derived from a completed scan of these exact file-state rows.
// Losing it only makes the next scan recheck files with racy timestamps.
pub(super) fn snapshot_mtime(
    directory: &Path,
    source: Signature,
) -> Option<super::MillisSinceEpoch> {
    let mut bytes = [0; 76];
    let mut file = File::open(directory.join("tree_state.timestamp")).ok()?;
    if file.metadata().ok()?.len() != bytes.len() as u64 {
        return None;
    }
    file.read_exact(&mut bytes).ok()?;
    if &bytes[..8] != b"KKTIME01"
        || bytes[8..64] != source.0
        || crc32fast::hash(&bytes[..72]) != u32_at(&bytes, 72)
    {
        return None;
    }
    let mtime = i64::from_le_bytes(bytes[64..72].try_into().unwrap());
    (mtime > 0).then_some(super::MillisSinceEpoch(mtime))
}

pub(super) fn save_snapshot_mtime(
    directory: &Path,
    source: Signature,
    mtime: super::MillisSinceEpoch,
) {
    let mut bytes = [0; 76];
    bytes[..8].copy_from_slice(b"KKTIME01");
    bytes[8..64].copy_from_slice(&source.0);
    bytes[64..72].copy_from_slice(&mtime.0.to_le_bytes());
    let crc = crc32fast::hash(&bytes[..72]);
    bytes[72..].copy_from_slice(&crc.to_le_bytes());
    if let Err(err) = write_named_cache(directory, "tree_state.timestamp", &bytes) {
        tracing::debug!(%err, "could not cache file-state snapshot timestamp");
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid file-state cache")
}

fn u64_at(bytes: &[u8], at: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(
        bytes
            .get(at..at.checked_add(8).ok_or_else(invalid)?)
            .ok_or_else(invalid)?
            .try_into()
            .unwrap(),
    ))
}

fn usize_at(bytes: &[u8], at: usize) -> io::Result<usize> {
    usize::try_from(u64_at(bytes, at)?).map_err(|_| invalid())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn archive_prefix(magic: &[u8; 8], bytes: &[u8]) -> io::Result<[u8; PREFIX_LEN]> {
    let len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
    let mut prefix = [0; PREFIX_LEN];
    prefix[..8].copy_from_slice(magic);
    prefix[8..12].copy_from_slice(&len.to_le_bytes());
    prefix[12..].copy_from_slice(&crc32fast::hash(bytes).to_le_bytes());
    Ok(prefix)
}

fn read_exact_aligned(reader: &mut impl io::Read, len: usize) -> io::Result<AlignedVec> {
    let mut bytes = AlignedVec::new();
    bytes.resize(len, 0);
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_archive(
    reader: &mut impl io::Read,
    magic: &[u8; 8],
    max_len: usize,
) -> io::Result<AlignedVec> {
    let mut prefix = [0; PREFIX_LEN];
    reader.read_exact(&mut prefix)?;
    let len = u32_at(&prefix, 8) as usize;
    if &prefix[..8] != magic || len > max_len {
        return Err(invalid());
    }
    let bytes = read_exact_aligned(reader, len)?;
    if crc32fast::hash(&bytes) != u32_at(&prefix, 12) {
        return Err(invalid());
    }
    Ok(bytes)
}

fn schema_crc() -> u32 {
    crc32fast::hash(include_bytes!("../protos/local_working_copy.proto"))
}

fn decode_metadata(bytes: &[u8]) -> io::Result<proto::TreeState> {
    let metadata = proto::TreeState::decode(bytes).map_err(|_| invalid())?;
    if !metadata.file_states.is_empty() || metadata.pending_lfs_checkout.is_some() {
        return Err(invalid());
    }
    Ok(metadata)
}

fn encode_metadata(metadata: &mut proto::TreeState) -> Vec<u8> {
    debug_assert!(metadata.file_states.is_empty());
    let pending = metadata.pending_lfs_checkout.take();
    let bytes = metadata.encode_to_vec();
    metadata.pending_lfs_checkout = pending;
    bytes
}

fn read_header(reader: &mut impl io::Read, file_len: u64) -> io::Result<(CacheHeader, [u8; 16])> {
    let bytes = read_archive(reader, MAGIC, MAX_HEADER_BYTES)?;
    let header = rkyv::from_bytes::<CacheHeader, ArchiveError>(&bytes).map_err(|_| invalid())?;
    let prefix_len = (PREFIX_LEN + bytes.len()) as u64;
    if header.schema_crc != schema_crc()
        || prefix_len.checked_add(header.body_len) != Some(file_len)
        || header
            .file_count
            .checked_mul(ROW as u64)
            .and_then(|len| len.checked_add(header.pending_len.unwrap_or_default()))
            .is_none_or(|len| len > header.body_len)
    {
        return Err(invalid());
    }
    Ok((header, base_id(&bytes)))
}

fn base_id(bytes: &[u8]) -> [u8; 16] {
    jj_core::content_hash::blake2b_hash(bytes)[..16]
        .try_into()
        .unwrap()
}

impl BaseCache {
    fn open(directory: &Path) -> io::Result<Self> {
        let mut file = File::open(directory.join(NAME))?;
        let len = file.metadata()?.len();
        let (header, id) = read_header(&mut file, len)?;
        Ok(Self { header, id, file })
    }
}

fn valid_state(row: &[u8]) -> bool {
    matches!(u32_at(row, 28), 0 | 2 | 3)
}

fn read_delta(
    directory: &Path,
    base_id: [u8; 16],
    source: Signature,
    count: u64,
) -> io::Result<Delta> {
    let mut file = File::open(directory.join(DELTA_NAME))?;
    let bytes = read_archive(&mut file, DELTA_MAGIC, MAX_DELTA_BYTES - PREFIX_LEN)?;
    if file.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    let delta = rkyv::from_bytes::<Delta, ArchiveError>(&bytes).map_err(|_| invalid())?;
    if delta.base_id != base_id
        || delta.source != source.0
        || delta.changes.len() > MAX_DELTA_ROWS
        || !delta.changes.is_sorted_by(|left, right| left.0 < right.0)
        || delta
            .changes
            .iter()
            .any(|(index, state)| *index >= count || !valid_state(state))
    {
        return Err(invalid());
    }
    Ok(delta)
}

fn write_delta(directory: &Path, delta: &Delta) -> io::Result<bool> {
    let bytes = rkyv::to_bytes::<ArchiveError>(delta).map_err(io::Error::other)?;
    if bytes.len() > MAX_DELTA_BYTES - PREFIX_LEN {
        return Ok(false);
    }
    let prefix = archive_prefix(DELTA_MAGIC, &bytes)?;
    write_cache_parts(directory, DELTA_NAME, &[&prefix, &bytes])?;
    Ok(true)
}

fn save_delta(
    directory: &Path,
    metadata: &mut proto::TreeState,
    entries: FileStateEntries<'_>,
    source: Signature,
    snapshot_validated: bool,
    pending_unchanged: bool,
) -> io::Result<bool> {
    let super::FileStateSource::Cached(cached) = entries.source else {
        return Ok(false);
    };
    if entries.start != 0 || entries.end != cached.count || cached.changes.len() > MAX_DELTA_ROWS {
        return Ok(false);
    }
    let pending_matches = match (&metadata.pending_lfs_checkout, cached.base_pending_len) {
        (None, None) | (Some(_), Some(0))
            if metadata
                .pending_lfs_checkout
                .as_ref()
                .is_none_or(Vec::is_empty) =>
        {
            true
        }
        (Some(_), Some(_)) => pending_unchanged,
        _ => false,
    };
    if !pending_matches {
        return Ok(false);
    }
    let base = BaseCache::open(directory)?;
    if base.id != cached.base_id {
        return Ok(false);
    }
    let delta = Delta {
        source: source.0,
        base_id: cached.base_id,
        snapshot_validated,
        metadata: encode_metadata(metadata),
        changes: cached
            .changes
            .iter()
            .map(|(&index, &state)| (index as u64, state))
            .collect(),
    };
    write_delta(directory, &delta)
}

impl CachedFileStates {
    pub(super) fn len(&self) -> usize {
        self.count
    }

    pub(super) fn entry(&self, index: usize) -> (&str, &[u8]) {
        self.entry_from_row(&self.rows(0..self.count)[index])
    }

    pub(super) fn rows(&self, range: Range<usize>) -> &[[u8; ROW]] {
        &self.bytes[self.row_start..self.row_start + self.count * ROW]
            .as_chunks::<ROW>()
            .0[range]
    }

    pub(super) fn entry_from_row<'a>(&'a self, row: &'a [u8; ROW]) -> (&'a str, &'a [u8]) {
        // Decode validated both offsets and UTF-8 boundaries before exposing rows.
        let offset = u64::from_le_bytes(row[32..40].try_into().unwrap()) as usize;
        let length = u64::from_le_bytes(row[40..48].try_into().unwrap()) as usize;
        (&self.paths[offset..offset + length], row)
    }
}

pub(super) fn replace(
    cached: &mut CachedFileStates,
    changed: &[(jj_core::repo_path::RepoPathBuf, super::FileState)],
) -> Option<()> {
    // Use the linear merge for bulk updates instead of repeated searches.
    let comparisons = cached.count.checked_ilog2().unwrap_or(0) as usize + 1;
    if changed.len().saturating_mul(comparisons) > cached.count {
        return None;
    }
    let entries = FileStateEntries::from_cached(cached);
    let positions = changed
        .iter()
        .map(|(path, _)| {
            entries
                .binary_search_by(|old| {
                    jj_core::repo_path::RepoPath::from_internal_string(old)
                        .unwrap()
                        .cmp(path)
                })
                .ok()
        })
        .collect::<Option<Vec<_>>>()?;
    let bytes = Arc::make_mut(&mut cached.bytes);
    for ((_, state), index) in changed.iter().zip(positions) {
        let start = cached.row_start + index * ROW;
        write_state(
            &mut bytes[start..start + 32],
            Some(super::file_state_to_proto(state)),
        );
        cached
            .changes
            .insert(index, bytes[start..start + 32].try_into().unwrap());
    }
    Some(())
}

fn write_state(row: &mut [u8], state: Option<proto::FileState>) {
    let value = state.unwrap_or_default();
    row[..8].copy_from_slice(&value.mtime_millis_since_epoch.to_le_bytes());
    row[8..16].copy_from_slice(&value.size.to_le_bytes());
    row[16..20].copy_from_slice(&value.file_type.to_le_bytes());
    row[20..24].copy_from_slice(
        &value
            .materialized_conflict_data
            .unwrap_or_default()
            .conflict_marker_len
            .to_le_bytes(),
    );
    row[24..28].copy_from_slice(&value.conversion_policy.to_le_bytes());
    let flags =
        u32::from(value.materialized_conflict_data.is_some()) | (u32::from(state.is_some()) << 1);
    row[28..32].copy_from_slice(&flags.to_le_bytes());
}

#[cfg(test)]
fn encode_tree_state(metadata: &proto::TreeState, entries: FileStateEntries<'_>) -> Vec<u8> {
    debug_assert!(metadata.file_states.is_empty());
    let paths_len: usize = entries.iter().map(|entry| entry.path.len()).sum();
    let mut bytes = Vec::with_capacity(metadata.encoded_len() + paths_len + entries.len() * ROW);
    metadata
        .encode(&mut bytes)
        .expect("Vec buffer cannot be exhausted");
    let mut proto = proto::FileStateEntry::default();
    for entry in entries.iter() {
        proto.path.clear();
        proto.path.push_str(entry.path);
        proto.state = entry.proto_state();
        // TreeState.file_states is repeated message field 2. Field ordering
        // is immaterial; entry ordering remains the map's repository order.
        bytes.push(0x12);
        proto
            .encode_length_delimited(&mut bytes)
            .expect("Vec buffer cannot be exhausted");
    }
    bytes
}

pub(super) fn state(row: &[u8]) -> Option<proto::FileState> {
    let flags = u32_at(row, 28);
    (flags & 2 != 0).then(|| proto::FileState {
        mtime_millis_since_epoch: i64::from_le_bytes(row[..8].try_into().unwrap()),
        size: u64::from_le_bytes(row[8..16].try_into().unwrap()),
        file_type: i32::from_le_bytes(row[16..20].try_into().unwrap()),
        materialized_conflict_data: (flags & 1 != 0).then(|| proto::MaterializedConflictData {
            conflict_marker_len: u32_at(row, 20),
        }),
        conversion_policy: u32_at(row, 24),
    })
}

#[cfg(test)]
fn decode(bytes: Vec<u8>, expected: Signature) -> io::Result<(proto::TreeState, CachedFileStates)> {
    let len = bytes.len() as u64;
    let mut reader = io::Cursor::new(bytes);
    let (header, id) = read_header(&mut reader, len)?;
    if header.source != expected.0 {
        return Err(invalid());
    }
    read_cache(reader, header, id, None).map(|(metadata, cached, _)| (metadata, cached))
}

fn read_body(reader: &mut impl io::Read, header: &CacheHeader) -> io::Result<AlignedVec> {
    let len = usize::try_from(header.body_len).map_err(|_| invalid())?;
    if len > isize::MAX as usize {
        return Err(invalid());
    }
    let bytes = read_exact_aligned(reader, len)?;
    if reader.read(&mut [0])? != 0 || crc32fast::hash(&bytes) != header.body_crc {
        return Err(invalid());
    }
    Ok(bytes)
}

fn read_cache(
    mut reader: impl io::Read,
    header: CacheHeader,
    base_id: [u8; 16],
    delta: Option<Delta>,
) -> io::Result<(proto::TreeState, CachedFileStates, bool)> {
    let mut bytes = read_body(&mut reader, &header)?;
    let body =
        rkyv::access::<ArchivedCacheBody<'_>, ArchiveError>(&bytes).map_err(|_| invalid())?;
    let rows = body.rows.as_ref();
    let paths = body.paths.as_ref();
    let pending = body.pending.as_ref();
    let count = usize::try_from(header.file_count).map_err(|_| invalid())?;
    if rows.len() % ROW != 0
        || rows.len() / ROW != count
        || pending.len() as u64 != header.pending_len.unwrap_or_default()
    {
        return Err(invalid());
    }
    let mut end = 0;
    for row in rows.chunks_exact(ROW) {
        let start = usize_at(row, 32)?;
        let length = usize_at(row, 40)?;
        if start != end || !valid_state(row) {
            return Err(invalid());
        }
        end = start.checked_add(length).ok_or_else(invalid)?;
        paths.get(start..end).ok_or_else(invalid)?;
    }
    if end != paths.len() {
        return Err(invalid());
    }
    let row_start = if rows.is_empty() {
        0
    } else {
        rows.as_ptr().addr() - bytes.as_ptr().addr()
    };
    let paths = Arc::new(paths.to_owned());
    let base_pending_len = header.pending_len.map(|_| pending.len());
    let mut metadata =
        decode_metadata(delta.as_ref().map_or(header.metadata.as_slice(), |delta| {
            delta.metadata.as_slice()
        }))?;
    metadata.pending_lfs_checkout = base_pending_len.map(|_| pending.to_vec());

    let mut changes = BTreeMap::new();
    let mut snapshot_validated = header.snapshot_validated;
    if let Some(delta) = delta {
        snapshot_validated = delta.snapshot_validated;
        for (index, state) in delta.changes {
            let index = index as usize;
            let start = row_start + index * ROW;
            bytes[start..start + 32].copy_from_slice(&state);
            changes.insert(index, state);
        }
    }
    Ok((
        metadata,
        CachedFileStates {
            bytes: Arc::new(bytes),
            paths,
            row_start,
            count,
            base_id,
            base_pending_len,
            changes,
        },
        snapshot_validated,
    ))
}

#[cfg(all(feature = "watchman", feature = "git"))]
#[cfg(test)]
pub(super) fn has_offloaded_pending(directory: &Path, expected: Signature) -> bool {
    let check =
        || -> io::Result<bool> {
            let base = BaseCache::open(directory)?;
            let metadata = if base.header.source == expected.0 {
                base.header.metadata
            } else {
                read_delta(directory, base.id, expected, base.header.file_count)?.metadata
            };
            Ok(base.header.pending_len.is_some_and(|len| len > 0)
                && decode_metadata(&metadata).is_ok())
        };
    check().unwrap_or(false)
}

pub(super) fn load(
    directory: &Path,
    expected: Signature,
) -> Option<(proto::TreeState, FileStatesMap)> {
    let base = BaseCache::open(directory).ok()?;
    let delta = if base.header.source == expected.0 {
        None
    } else {
        Some(read_delta(directory, base.id, expected, base.header.file_count).ok()?)
    };
    let (metadata, cached, snapshot_validated) =
        read_cache(base.file, base.header, base.id, delta).ok()?;
    Some((
        metadata,
        FileStatesMap {
            data: Vec::new(),
            cached: Some(cached),
            snapshot_validated,
            dirty_rows: BTreeMap::new(),
            reset_rows: false,
            rebuilt_base: None,
        },
    ))
}

pub(super) fn sparse(directory: &Path, expected: Signature) -> Option<SparseTreeState> {
    if let Some(cached) = fs::read(directory.join(SPARSE_NAME))
        .ok()
        .and_then(|bytes| decode_sparse(&bytes, expected))
    {
        return Some(cached);
    }
    let base = BaseCache::open(directory).ok()?;
    if base.header.source != expected.0 {
        return None;
    }
    let sparse = SparseTreeState::decode(base.header.metadata.as_slice()).ok()?;
    save_sparse(directory, &sparse, expected);
    Some(sparse)
}

fn decode_sparse(bytes: &[u8], expected: Signature) -> Option<SparseTreeState> {
    if bytes.len() < SPARSE_HEADER
        || &bytes[..8] != SPARSE_MAGIC
        || bytes[8..64] != expected.0
        || u32_at(bytes, 64)
            != crc32fast::hash(include_bytes!("../protos/local_working_copy.proto"))
        || u32_at(bytes, 68) != crc32fast::hash(&bytes[SPARSE_HEADER..])
    {
        return None;
    }
    SparseTreeState::decode(&bytes[SPARSE_HEADER..]).ok()
}

fn save_sparse(directory: &Path, sparse: &SparseTreeState, source: Signature) {
    let body = sparse.encode_to_vec();
    let mut bytes = Vec::with_capacity(SPARSE_HEADER + body.len());
    bytes.extend(SPARSE_MAGIC);
    bytes.extend(source.0);
    bytes.extend(
        crc32fast::hash(include_bytes!("../protos/local_working_copy.proto")).to_le_bytes(),
    );
    bytes.extend(crc32fast::hash(&body).to_le_bytes());
    bytes.extend(body);
    if let Err(err) = write_named_cache(directory, SPARSE_NAME, &bytes) {
        tracing::debug!(%err, "could not persist sparse-pattern cache");
    }
}

fn encode_body(
    metadata: &mut proto::TreeState,
    entries: FileStateEntries<'_>,
    source: Signature,
    snapshot_validated: bool,
) -> io::Result<(CacheHeader, AlignedVec)> {
    let (rows, paths): (Cow<'_, [u8]>, Cow<'_, str>) = match entries.source {
        super::FileStateSource::Cached(cached)
            if entries.start == 0 && entries.end == cached.count =>
        {
            let end = cached.row_start + cached.count * ROW;
            (
                Cow::Borrowed(&cached.bytes[cached.row_start..end]),
                Cow::Borrowed(&cached.paths),
            )
        }
        _ => {
            let mut rows = Vec::with_capacity(entries.len() * ROW);
            let mut paths = String::new();
            for entry in entries.iter() {
                let mut row = [0; ROW];
                write_state(&mut row, entry.proto_state());
                row[32..40].copy_from_slice(&(paths.len() as u64).to_le_bytes());
                row[40..48].copy_from_slice(&(entry.path.len() as u64).to_le_bytes());
                rows.extend(row);
                paths.push_str(entry.path);
            }
            (Cow::Owned(rows), Cow::Owned(paths))
        }
    };
    let pending = metadata.pending_lfs_checkout.as_deref();
    let pending_len = pending.map(|bytes| bytes.len() as u64);
    let body = archive_body(&CacheBody {
        rows: &rows,
        paths: &paths,
        pending: pending.unwrap_or_default(),
    })
    .map_err(io::Error::other)?;
    let header = CacheHeader {
        source: source.0,
        file_count: entries.len() as u64,
        body_len: body.len() as u64,
        body_crc: crc32fast::hash(&body),
        schema_crc: schema_crc(),
        pending_len,
        snapshot_validated,
        metadata: encode_metadata(metadata),
    };
    Ok((header, body))
}

fn archive_body(body: &CacheBody<'_>) -> Result<AlignedVec, ArchiveError> {
    // The payloads are byte-aligned. The archived root may need padding.
    let root_align = std::mem::align_of::<ArchivedCacheBody<'_>>();
    let root_size = std::mem::size_of::<ArchivedCacheBody<'_>>();
    let capacity = body
        .rows
        .len()
        .checked_add(body.paths.len())
        .and_then(|size| size.checked_add(body.pending.len()))
        .and_then(|size| size.checked_next_multiple_of(root_align))
        .and_then(|size| size.checked_add(root_size));
    // The serializer writes rows first and AlignedVec rounds that write up to
    // a power of two. Keep the original allocation when the entire body fits.
    if !body.rows.is_empty()
        && let Some(first_capacity) = body.rows.len().checked_next_power_of_two()
        && let Some(capacity) = capacity
        && capacity > first_capacity
        && capacity <= AlignedVec::<16>::MAX_CAPACITY
    {
        rkyv::api::high::to_bytes_in(body, AlignedVec::with_capacity(capacity))
    } else {
        rkyv::to_bytes(body)
    }
}

fn encode_header(header: &CacheHeader) -> io::Result<([u8; PREFIX_LEN], AlignedVec)> {
    let bytes = rkyv::to_bytes::<ArchiveError>(header).map_err(io::Error::other)?;
    if bytes.len() > MAX_HEADER_BYTES {
        return Err(invalid());
    }
    Ok((archive_prefix(MAGIC, &bytes)?, bytes))
}

#[cfg(test)]
fn encode(
    metadata: &mut proto::TreeState,
    entries: FileStateEntries<'_>,
    source: Signature,
    snapshot_validated: bool,
) -> Vec<u8> {
    let (header, body) = encode_body(metadata, entries, source, snapshot_validated).unwrap();
    let (prefix, bytes) = encode_header(&header).unwrap();
    [&prefix[..], &bytes[..], &body[..]].concat()
}

pub(super) fn save(
    directory: &Path,
    metadata: &mut proto::TreeState,
    entries: FileStateEntries<'_>,
    source: Signature,
    snapshot_validated: bool,
    pending_unchanged: bool,
) {
    let _ = save_cache(
        directory,
        metadata,
        entries,
        source,
        snapshot_validated,
        pending_unchanged,
        false,
    );
}

pub(super) fn rebuild_without_pending(
    directory: &Path,
    metadata: &mut proto::TreeState,
    entries: FileStateEntries<'_>,
    source: Signature,
) -> Option<RebuiltBase> {
    debug_assert!(metadata.pending_lfs_checkout.is_none());
    save_cache(directory, metadata, entries, source, false, false, true)
}

fn save_cache(
    directory: &Path,
    metadata: &mut proto::TreeState,
    entries: FileStateEntries<'_>,
    source: Signature,
    snapshot_validated: bool,
    pending_unchanged: bool,
    capture_rebuilt: bool,
) -> Option<RebuiltBase> {
    let threshold = if source.0.starts_with(MANAGED_SOURCE) {
        MIN_MANAGED_FILES
    } else {
        MIN_FILES
    };
    if entries.len() < threshold {
        return None;
    }
    let result = if save_delta(
        directory,
        metadata,
        entries,
        source,
        snapshot_validated,
        pending_unchanged,
    )
    .unwrap_or(false)
    {
        Ok(None)
    } else {
        encode_body(metadata, entries, source, snapshot_validated).and_then(|(header, body)| {
            let bytes = write_base(directory, &header, &body)?;
            Ok(capture_rebuilt.then(|| RebuiltBase {
                source,
                id: base_id(&bytes),
                file_count: header.file_count,
            }))
        })
    };
    if let Err(err) = &result {
        tracing::debug!(%err, "could not persist file-state cache");
    }
    save_sparse_for_metadata(directory, metadata, source);
    result.ok().flatten()
}

pub(super) fn reuse_rebuilt_base(
    directory: &Path,
    metadata: &mut proto::TreeState,
    file_count: usize,
    rebuilt: RebuiltBase,
    source: Signature,
    snapshot_validated: bool,
) -> io::Result<bool> {
    if rebuilt.source == source
        || rebuilt.source.0[..24] != source.0[..24]
        || rebuilt.file_count != file_count as u64
        || metadata.pending_lfs_checkout.is_some()
    {
        return Ok(false);
    }

    let base = BaseCache::open(directory)?;
    if base.id != rebuilt.id || base.header.source != rebuilt.source.0 {
        return Ok(false);
    }
    let mut file = base.file;
    let mut body = (&mut file).take(base.header.body_len);
    let mut buffer = [0; 32 * 1024];
    let mut checksum = crc32fast::Hasher::new();
    loop {
        let count = body.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        checksum.update(&buffer[..count]);
    }
    if body.limit() != 0 || file.read(&mut [0])? != 0 || checksum.finalize() != base.header.body_crc
    {
        return Ok(false);
    }

    let written = write_delta(
        directory,
        &Delta {
            source: source.0,
            base_id: rebuilt.id,
            snapshot_validated,
            metadata: encode_metadata(metadata),
            changes: Vec::new(),
        },
    )?;
    if written {
        save_sparse_for_metadata(directory, metadata, source);
    }
    Ok(written)
}

fn save_sparse_for_metadata(directory: &Path, metadata: &proto::TreeState, source: Signature) {
    save_sparse(
        directory,
        &SparseTreeState {
            sparse_patterns: metadata.sparse_patterns.clone(),
        },
        source,
    );
}

fn write_base(directory: &Path, header: &CacheHeader, body: &[u8]) -> io::Result<AlignedVec> {
    let (prefix, bytes) = encode_header(header)?;
    write_cache_parts(directory, NAME, &[&prefix, &bytes, body])?;
    Ok(bytes)
}

fn write_named_cache(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    write_cache_parts(directory, name, &[bytes])
}

fn write_cache_parts(directory: &Path, name: &str, parts: &[&[u8]]) -> io::Result<()> {
    let mut file = super::new_temp_file_with_default_permissions(directory)?;
    for part in parts {
        file.write_all(part)?;
    }
    // These files are rebuildable and checked against durable tree_state.
    // Publish atomically, but let crash loss or damage become a cache miss
    // rather than synchronizing the disk again for each derived file.
    file.persist(directory.join(name))
        .map_err(|err| err.error)?;
    Ok(())
}

pub(super) fn update_validation(directory: &Path, source: Signature, validated: bool) {
    let result = (|| -> io::Result<()> {
        let mut base = BaseCache::open(directory)?;
        if base.header.source != source.0 {
            let mut delta = read_delta(directory, base.id, source, base.header.file_count)?;
            if delta.snapshot_validated != validated {
                delta.snapshot_validated = validated;
                if !write_delta(directory, &delta)? {
                    return Err(invalid());
                }
            }
            return Ok(());
        }
        if base.header.snapshot_validated == validated {
            return Ok(());
        }
        let body = read_body(&mut base.file, &base.header)?;
        base.header.snapshot_validated = validated;
        write_base(directory, &base.header, &body).map(drop)
    })();
    if let Err(err) = result {
        tracing::debug!(%err, "could not update file-state cache validation");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use jj_core::repo_path::RepoPath;
    use jj_core::repo_path::RepoPathBuf;

    #[test]
    fn reserving_archive_body_capacity_preserves_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let rows = [0; ROW * 4];
        let pending = [7; 17];
        for rows in [&rows[..0], &rows[..ROW], &rows[..ROW * 2], &rows[..]] {
            for paths in ["", "path", "one/filetwo/file"] {
                for count in 0..=pending.len() {
                    let body = CacheBody {
                        rows,
                        paths,
                        pending: &pending[..count],
                    };
                    let parent = rkyv::to_bytes::<ArchiveError>(&body)?;
                    let candidate = archive_body(&body)?;
                    assert_eq!(candidate.as_slice(), parent.as_slice());
                    if rows.is_empty() || parent.len() <= rows.len().next_power_of_two() {
                        assert_eq!(candidate.capacity(), parent.capacity());
                    } else {
                        assert_eq!(candidate.capacity(), parent.len());
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn snapshot_timestamp_requires_matching_intact_source() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let source = Signature::managed([1; 16], [2; 16]);
        let time = super::super::MillisSinceEpoch(123);
        assert_eq!(snapshot_mtime(directory.path(), source), None);
        save_snapshot_mtime(directory.path(), source, time);
        assert_eq!(snapshot_mtime(directory.path(), source), Some(time));
        assert_eq!(
            snapshot_mtime(directory.path(), Signature::managed([1; 16], [3; 16])),
            None
        );
        assert_eq!(
            snapshot_mtime(directory.path(), Signature::managed([4; 16], [2; 16])),
            None
        );
        let path = directory.path().join("tree_state.timestamp");
        let original = fs::read(&path)?;
        let mut damaged = original.clone();
        damaged[64] ^= 1;
        fs::write(&path, &damaged)?;
        assert_eq!(snapshot_mtime(directory.path(), source), None);
        fs::write(&path, &original[..75])?;
        assert_eq!(snapshot_mtime(directory.path(), source), None);
        save_snapshot_mtime(directory.path(), source, super::super::MillisSinceEpoch(0));
        assert_eq!(snapshot_mtime(directory.path(), source), None);
        Ok(())
    }

    fn fixtures(count: usize) -> FileStatesMap {
        let entries = (0..count)
            .map(|index| proto::FileStateEntry {
                path: format!("dir-{}/file-{index:05}", index % 3),
                state: Some(proto::FileState {
                    mtime_millis_since_epoch: -(index as i64),
                    size: u64::MAX - index as u64,
                    file_type: (index % 5) as i32,
                    materialized_conflict_data: (index % 2 == 0).then_some(
                        proto::MaterializedConflictData {
                            conflict_marker_len: index as u32,
                        },
                    ),
                    conversion_policy: index as u32,
                }),
            })
            .collect();
        FileStatesMap::from_proto(entries, false)
    }

    #[test]
    fn rebuilt_base_accepts_new_source_and_preserves_old_read() {
        let dir = tempfile::tempdir().unwrap();
        let map = fixtures(MIN_FILES);
        let rows = map.all().data;
        let old = Signature::managed([1; 16], [2; 16]);
        let new = Signature::managed([1; 16], [3; 16]);
        let mut metadata = proto::TreeState {
            sparse_patterns: Some(proto::SparsePatterns {
                prefixes: vec!["old-path".to_owned()],
            }),
            ..Default::default()
        };
        let rebuilt = rebuild_without_pending(dir.path(), &mut metadata, rows, old).unwrap();
        let original = metadata.clone();
        metadata.conversion_fingerprint = Some(42);
        metadata.sparse_patterns = Some(proto::SparsePatterns {
            prefixes: vec!["new-path".to_owned()],
        });
        assert!(
            !reuse_rebuilt_base(dir.path(), &mut metadata, rows.len(), rebuilt, old, true).unwrap()
        );

        let other_collection = Signature::managed([4; 16], [3; 16]);
        assert!(
            !reuse_rebuilt_base(
                dir.path(),
                &mut metadata,
                rows.len(),
                rebuilt,
                other_collection,
                true,
            )
            .unwrap()
        );
        metadata.pending_lfs_checkout = Some(Vec::new());
        assert!(
            !reuse_rebuilt_base(dir.path(), &mut metadata, rows.len(), rebuilt, new, true).unwrap()
        );
        metadata.pending_lfs_checkout = None;
        assert!(
            reuse_rebuilt_base(dir.path(), &mut metadata, rows.len(), rebuilt, new, true).unwrap()
        );
        assert_eq!(BaseCache::open(dir.path()).unwrap().id, rebuilt.id);
        assert_eq!(
            sparse(dir.path(), new).unwrap().sparse_patterns,
            metadata.sparse_patterns
        );
        fs::remove_file(dir.path().join(SPARSE_NAME)).unwrap();
        assert!(sparse(dir.path(), new).is_none());

        let (old_metadata, old_map) = load(dir.path(), old).unwrap();
        assert_eq!(old_metadata, original);
        assert!(!old_map.snapshot_validated);
        let (new_metadata, new_map) = load(dir.path(), new).unwrap();
        assert_eq!(new_metadata, metadata);
        assert!(new_map.snapshot_validated);
        for loaded in [old_map, new_map] {
            assert_eq!(
                loaded.all().entries_to_proto(),
                map.all().entries_to_proto()
            );
        }
    }

    #[test]
    fn rebuilt_base_checks_body_and_missing_delta_can_use_full_write() {
        let dir = tempfile::tempdir().unwrap();
        let map = fixtures(MIN_FILES);
        let rows = map.all().data;
        let old = Signature::managed([1; 16], [2; 16]);
        let new = Signature::managed([1; 16], [3; 16]);
        let mut metadata = proto::TreeState::default();
        let rebuilt = rebuild_without_pending(dir.path(), &mut metadata, rows, old).unwrap();
        let file = dir.path().join(NAME);
        let mut bad_body = fs::read(&file).unwrap();
        *bad_body.last_mut().unwrap() ^= 1;
        fs::write(&file, bad_body).unwrap();
        assert!(
            !reuse_rebuilt_base(dir.path(), &mut metadata, rows.len(), rebuilt, new, true).unwrap()
        );
        assert!(load(dir.path(), old).is_none());

        save(dir.path(), &mut metadata, rows, new, true, false);
        let (_, repaired) = load(dir.path(), new).unwrap();
        assert!(repaired.snapshot_validated);
        assert_eq!(
            repaired.all().entries_to_proto(),
            map.all().entries_to_proto()
        );

        let rebuilt = rebuild_without_pending(dir.path(), &mut metadata, rows, old).unwrap();
        fs::create_dir(dir.path().join(DELTA_NAME)).unwrap();
        assert!(
            reuse_rebuilt_base(dir.path(), &mut metadata, rows.len(), rebuilt, new, true).is_err()
        );
        save(dir.path(), &mut metadata, rows, new, true, false);
        let (_, restored) = load(dir.path(), new).unwrap();
        assert!(restored.snapshot_validated);
        assert_eq!(
            restored.all().entries_to_proto(),
            map.all().entries_to_proto()
        );
    }

    #[test]
    fn failed_rebuild_does_not_capture_a_base() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(NAME)).unwrap();
        let map = fixtures(MIN_FILES);
        let mut metadata = proto::TreeState::default();
        let source = Signature::managed([1; 16], [2; 16]);
        assert!(
            rebuild_without_pending(dir.path(), &mut metadata, map.all().data, source).is_none()
        );
    }

    #[test]
    fn cached_file_states_merge_deletions_in_repository_order() {
        let entries = ["z/file", "a.c", "a/b", "a/b/child", "a/b#", "a"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| proto::FileStateEntry {
                path: path.to_owned(),
                state: (index != 1).then_some(proto::FileState {
                    size: index as u64,
                    conversion_policy: index as u32,
                    ..Default::default()
                }),
            })
            .collect();
        let original = FileStatesMap::from_proto(entries, false);
        let signature = Signature([0; 56]);
        let mut metadata = proto::TreeState::default();
        let (_, cached) = decode(
            encode(&mut metadata, original.all().data, signature, true),
            signature,
        )
        .unwrap();
        let changed = vec![(
            RepoPathBuf::from_internal_string("a/b/child").unwrap(),
            super::super::FileState::placeholder(),
        )];

        for deleted in [
            &["0"][..],
            &["a/b", "a/b/absent"],
            &["z/file"],
            &["a", "a/b", "a/b/child", "a/b#", "a.c", "z/file"],
        ] {
            let mut reference = original.clone();
            let mut files = FileStatesMap::new();
            files.cached = Some(cached.clone());
            files.snapshot_validated = true;
            reference.merge_in(changed.clone(), &HashSet::new());
            files.merge_in(changed.clone(), &HashSet::new());
            assert!(files.cached.is_some());
            let deleted = deleted
                .iter()
                .map(|path| RepoPathBuf::from_internal_string(*path).unwrap())
                .collect();
            reference.merge_in(Vec::new(), &deleted);
            files.merge_in(Vec::new(), &deleted);

            assert!(files.cached.is_none());
            assert!(!files.snapshot_validated);
            assert_eq!(
                files.all().entries_to_proto(),
                reference.all().entries_to_proto()
            );
            assert_eq!(files.dirty_rows, reference.dirty_rows);
        }
    }

    #[test]
    fn cached_file_states_merge_deletions_in_decode_order() {
        let mut reference = FileStatesMap::new();
        reference.data = ["z", "y", "a", "b", "a"]
            .into_iter()
            .map(|path| proto::FileStateEntry {
                path: path.to_owned(),
                state: None,
            })
            .collect();
        let signature = Signature([0; 56]);
        let mut metadata = proto::TreeState::default();
        let (_, cached) = decode(
            encode(&mut metadata, FileStateEntries::from_proto(&reference.data), signature, false),
            signature,
        )
        .unwrap();
        let mut files = FileStatesMap::new();
        files.cached = Some(cached);
        let deleted = HashSet::from([RepoPathBuf::from_internal_string("a").unwrap()]);
        reference.merge_in(Vec::new(), &deleted);
        files.merge_in(Vec::new(), &deleted);
        assert_eq!(
            files.data,
            reference.data
        );
        assert_eq!(
            files.data.iter().map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["z", "y", "b"]
        );
    }

    #[test]
    fn cached_views_preserve_lookup_prefix_and_mutation() {
        let mut original = fixtures(32);
        let signature = Signature([0; 56]);
        let mut metadata = proto::TreeState {
            sparse_patterns: Some(proto::SparsePatterns {
                prefixes: vec!["dir-0".to_owned()],
            }),
            pending_lfs_checkout: Some(vec![0xff]),
            ..Default::default()
        };
        let (decoded, cached) = decode(
            encode(&mut metadata, original.all().data, signature, false),
            signature,
        )
        .unwrap();
        assert_eq!(decoded, metadata);
        let mut cached = FileStatesMap {
            data: Vec::new(),
            cached: Some(cached),
            snapshot_validated: false,
            dirty_rows: BTreeMap::new(),
            reset_rows: false,
            rebuilt_base: None,
        };
        assert_eq!(
            cached.all().entries_to_proto(),
            original.all().entries_to_proto()
        );
        for directory in ["", "dir-0", "dir-1", "missing"] {
            let path = RepoPath::from_internal_string(directory).unwrap();
            assert_eq!(
                cached.all().prefixed(path).entries_to_proto(),
                original.all().prefixed(path).entries_to_proto()
            );
        }
        for entry in original.all().data.iter() {
            let path = RepoPath::from_internal_string(entry.path).unwrap();
            assert_eq!(cached.all().get(path), original.all().get(path));
            let (parent, name) = path.split().unwrap();
            assert_eq!(
                cached.all().prefixed(parent).get_at(parent, name),
                original.all().get(path)
            );
        }
        let edited = vec![(
            RepoPathBuf::from_internal_string("dir-0/file-00000").unwrap(),
            super::super::FileState::placeholder(),
        )];
        cached.merge_in(edited.clone(), &HashSet::new());
        original.merge_in(edited, &HashSet::new());
        let mut expected = metadata.clone();
        expected.file_states = original.all().entries_to_proto();
        let bytes = encode_tree_state(&metadata, cached.all().data);
        assert_eq!(
            proto::TreeState::decode(bytes.as_slice()).unwrap(),
            expected
        );
        let bytes = encode(&mut metadata, cached.all().data, signature, false);
        let (_, reloaded) = decode(bytes, signature).unwrap();
        assert_eq!(
            super::super::FileStates::from_cached(&reloaded).entries_to_proto(),
            expected.file_states
        );
        let modified = vec![
            (
                RepoPathBuf::from_internal_string("dir-0/file-00000").unwrap(),
                super::super::FileState::placeholder(),
            ),
            (
                RepoPathBuf::from_internal_string("dir-0/new").unwrap(),
                super::super::FileState::placeholder(),
            ),
        ];
        let deleted =
            HashSet::from([RepoPathBuf::from_internal_string("dir-1/file-00001").unwrap()]);
        cached.merge_in(modified.clone(), &deleted);
        original.merge_in(modified, &deleted);
        assert_eq!(
            cached.all().entries_to_proto(),
            original.all().entries_to_proto()
        );
        cached.clear();
        assert!(cached.all().is_empty());
    }

    #[test]
    fn pending_segments_preserve_presence_and_opaque_bytes() {
        let map = fixtures(4);
        let source = Signature([0; 56]);
        for pending in [None, Some(Vec::new()), Some(vec![0xff; 512 * 1024])] {
            let mut metadata = proto::TreeState {
                pending_lfs_checkout: pending,
                ..Default::default()
            };
            let expected = metadata.clone();
            let bytes = encode(&mut metadata, map.all().data, source, false);
            assert_eq!(metadata, expected);
            let (actual, cached) = decode(bytes, source).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(
                FileStatesMap {
                    data: Vec::new(),
                    cached: Some(cached),
                    snapshot_validated: false,
                    dirty_rows: BTreeMap::new(),
                    reset_rows: false,
                    rebuilt_base: None,
                }
                .all()
                .entries_to_proto(),
                map.all().entries_to_proto()
            );
        }
    }

    #[test]
    fn cache_rejects_invalid_archived_layout() {
        let map = fixtures(4);
        let source = Signature([0; 56]);
        let (mut header, body) = encode_body(
            &mut proto::TreeState::default(),
            map.all().data,
            source,
            false,
        )
        .unwrap();
        header.file_count = u64::MAX;
        let (prefix, metadata) = encode_header(&header).unwrap();
        let damaged = [&prefix[..], &metadata[..], &body[..]].concat();
        assert!(decode(damaged, source).is_err());

        header.file_count = 4;
        let mut damaged_body = body.to_vec();
        // A valid checksum alone does not make the archived root valid.
        let start = damaged_body.len() - std::mem::size_of::<ArchivedCacheBody<'_>>();
        damaged_body[start..].fill(0xff);
        header.body_crc = crc32fast::hash(&damaged_body);
        let (prefix, metadata) = encode_header(&header).unwrap();
        assert!(decode([&prefix[..], &metadata[..], &damaged_body].concat(), source).is_err());
    }

    #[cfg(all(feature = "watchman", feature = "git"))]
    #[test]
    fn pending_probe_checks_metadata_and_length_without_loading_the_body() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let map = fixtures(4);
        let source = Signature([0; 56]);
        let path = root.path().join(NAME);
        assert!(!has_offloaded_pending(root.path(), source));
        for pending in [None, Some(Vec::new()), Some(vec![42; 128])] {
            let expected = pending.as_ref().is_some_and(|data| !data.is_empty());
            let mut metadata = proto::TreeState {
                pending_lfs_checkout: pending,
                ..Default::default()
            };
            fs::write(&path, encode(&mut metadata, map.all().data, source, false))?;
            assert_eq!(has_offloaded_pending(root.path(), source), expected);
        }
        let original = fs::read(&path)?;
        assert!(!has_offloaded_pending(root.path(), Signature([1; 56])));
        fs::write(&path, &original[..original.len() - 1])?;
        assert!(!has_offloaded_pending(root.path(), source));
        let mut damaged = original.clone();
        damaged[PREFIX_LEN] ^= 1;
        fs::write(&path, &damaged)?;
        assert!(!has_offloaded_pending(root.path(), source));
        let mut damaged = original;
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&path, &damaged)?;
        assert!(has_offloaded_pending(root.path(), source));
        assert!(load(root.path(), source).is_none());
        damaged[..8].copy_from_slice(b"KKSTC003");
        fs::write(&path, &damaged)?;
        assert!(!has_offloaded_pending(root.path(), source));
        assert!(load(root.path(), source).is_none());
        Ok(())
    }

    #[test]
    fn cache_rejects_stale_headers_truncation_and_corruption() {
        let map = fixtures(4);
        let signature = Signature([0; 56]);
        let bytes = encode(
            &mut proto::TreeState::default(),
            map.all().data,
            signature,
            false,
        );
        assert!(decode(bytes.clone(), Signature([1; 56])).is_err());
        for length in [0, PREFIX_LEN - 1, bytes.len() - 1] {
            assert!(decode(bytes[..length].to_vec(), signature).is_err());
        }
        for offset in [0, 8, 12, PREFIX_LEN, bytes.len() - 1] {
            let mut corrupted = bytes.clone();
            corrupted[offset] ^= 1;
            assert!(decode(corrupted, signature).is_err());
        }
    }

    #[test]
    fn sparse_cache_is_independent_and_rejects_stale_or_corrupt_data() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = Signature([0; 56]);
        let expected = SparseTreeState {
            sparse_patterns: Some(proto::SparsePatterns {
                prefixes: vec!["selected".to_owned()],
            }),
        };
        save_sparse(root.path(), &expected, source);
        let bytes = fs::read(root.path().join(SPARSE_NAME))?;
        assert!(bytes.len() < 128);
        assert_eq!(
            sparse(root.path(), source).unwrap().sparse_patterns,
            expected.sparse_patterns
        );
        assert!(decode_sparse(&bytes, Signature([1; 56])).is_none());
        for length in [0, SPARSE_HEADER - 1, bytes.len() - 1] {
            assert!(decode_sparse(&bytes[..length], source).is_none());
        }
        for offset in [0, 8, 64, 68, bytes.len() - 1] {
            let mut corrupted = bytes.clone();
            corrupted[offset] ^= 1;
            assert!(decode_sparse(&corrupted, source).is_none());
        }
        Ok(())
    }

    #[test]
    fn small_managed_cache_retains_validation_for_the_same_source() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let source = Signature::managed([1; 16], [2; 16]);
        let mut metadata = proto::TreeState {
            pending_lfs_checkout: Some(vec![42; 512]),
            ..Default::default()
        };
        for count in [MIN_MANAGED_FILES - 1, MIN_MANAGED_FILES] {
            let files = fixtures(count);
            let entries = files.all().data;
            save(root.path(), &mut metadata, entries, source, false, false);
            if count < MIN_MANAGED_FILES {
                assert!(load(root.path(), source).is_none());
                continue;
            }

            assert!(!load(root.path(), source).unwrap().1.snapshot_validated);
            update_validation(root.path(), source, true);
            let (actual, loaded) = load(root.path(), source).unwrap();
            assert!(loaded.snapshot_validated);
            assert_eq!(actual, metadata);
            assert_eq!(
                loaded.all().entries_to_proto(),
                files.all().entries_to_proto()
            );
            for other in [
                Signature::managed([3; 16], [2; 16]),
                Signature::managed([1; 16], [3; 16]),
            ] {
                assert!(load(root.path(), other).is_none());
            }

            fs::remove_file(root.path().join(NAME))?;
            assert!(load(root.path(), source).is_none());
        }

        Ok(())
    }

    #[test]
    fn cache_covers_small_submodule_file_sets() -> io::Result<()> {
        for count in [MIN_FILES - 1, 2000] {
            let root = tempfile::tempdir()?;
            let files = fixtures(count);
            let mut metadata = proto::TreeState::default();
            let source = Signature([1; 56]);
            save(
                root.path(),
                &mut metadata,
                files.all().data,
                source,
                true,
                false,
            );
            let cached = load(root.path(), source);
            if count < MIN_FILES {
                assert!(cached.is_none());
            } else {
                let (actual, loaded) = cached.expect("small submodule should use the cache");
                assert_eq!(actual, metadata);
                assert!(loaded.snapshot_validated);
                assert_eq!(
                    loaded.all().entries_to_proto(),
                    files.all().entries_to_proto()
                );
                assert!(load(root.path(), Signature([2; 56])).is_none());
                fs::remove_file(root.path().join(NAME))?;
                assert!(load(root.path(), source).is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn incremental_cache_preserves_base_and_rejects_stale_or_damaged_updates() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let mut reference = fixtures(MIN_FILES);
        let mut metadata = proto::TreeState {
            pending_lfs_checkout: Some(vec![0xff; 512 * 1024]),
            ..Default::default()
        };
        let base_source = Signature([1; 56]);
        save(
            root.path(),
            &mut metadata,
            reference.all().data,
            base_source,
            false,
            false,
        );
        let base = fs::read(root.path().join(NAME))?;
        let (_, mut loaded) = load(root.path(), base_source).unwrap();
        let unchanged = loaded.clone();
        for (round, path) in ["dir-0/file-00000", "dir-1/file-00001"]
            .into_iter()
            .enumerate()
        {
            let changed = vec![(
                RepoPathBuf::from_internal_string(path).unwrap(),
                super::super::FileState::placeholder(),
            )];
            loaded.merge_in(changed.clone(), &HashSet::new());
            reference.merge_in(changed, &HashSet::new());
            metadata.tree_ids = vec![vec![round as u8; 20]];
            let source = Signature([round as u8 + 2; 56]);
            save(
                root.path(),
                &mut metadata,
                loaded.all().data,
                source,
                false,
                true,
            );
            assert_eq!(fs::read(root.path().join(NAME))?, base);
            assert!(fs::metadata(root.path().join(DELTA_NAME))?.len() < 1024);
            #[cfg(all(feature = "watchman", feature = "git"))]
            assert!(has_offloaded_pending(root.path(), source));
            let (actual, next) = load(root.path(), source).unwrap();
            assert_eq!(actual, metadata);
            assert_eq!(
                next.all().entries_to_proto(),
                reference.all().entries_to_proto()
            );
            update_validation(root.path(), source, true);
            assert!(load(root.path(), source).unwrap().1.snapshot_validated);
            update_validation(root.path(), source, false);
            assert!(!load(root.path(), source).unwrap().1.snapshot_validated);
            loaded = next;
        }
        assert_eq!(
            unchanged.all().entries_to_proto(),
            fixtures(MIN_FILES).all().entries_to_proto()
        );
        let source = Signature([3; 56]);
        assert!(load(root.path(), Signature([4; 56])).is_none());
        let delta = fs::read(root.path().join(DELTA_NAME))?;
        for length in [0, PREFIX_LEN - 1, delta.len() - 1] {
            fs::write(root.path().join(DELTA_NAME), &delta[..length])?;
            assert!(load(root.path(), source).is_none());
            #[cfg(all(feature = "watchman", feature = "git"))]
            assert!(!has_offloaded_pending(root.path(), source));
        }
        fs::write(root.path().join(DELTA_NAME), &delta)?;
        let base_archive = BaseCache::open(root.path())?;
        for mode in 0..4 {
            let mut damaged = read_delta(root.path(), base_archive.id, source, MIN_FILES as u64)?;
            match mode {
                0 => damaged.changes[0].0 = MIN_FILES as u64,
                1 => damaged.changes[1].0 = damaged.changes[0].0,
                2 => damaged.changes[0].1[28] = 1,
                _ => damaged.base_id[0] ^= 1,
            }
            assert!(write_delta(root.path(), &damaged)?);
            assert!(load(root.path(), source).is_none());
            #[cfg(all(feature = "watchman", feature = "git"))]
            assert!(!has_offloaded_pending(root.path(), source));
            fs::write(root.path().join(DELTA_NAME), &delta)?;
        }
        fs::remove_file(root.path().join(DELTA_NAME))?;
        #[cfg(all(feature = "watchman", feature = "git"))]
        assert!(!has_offloaded_pending(root.path(), source));
        fs::write(root.path().join(DELTA_NAME), &delta)?;
        let mut damaged = base.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(root.path().join(NAME), damaged)?;
        assert!(load(root.path(), source).is_none());
        let different = encode(&mut metadata, reference.all().data, base_source, false);
        fs::write(root.path().join(NAME), different)?;
        assert!(load(root.path(), source).is_none());
        fs::remove_file(root.path().join(NAME))?;
        assert!(load(root.path(), source).is_none());
        Ok(())
    }

    #[test]
    fn incremental_cache_falls_back_on_pending_changes_and_publication_failure() -> io::Result<()> {
        for pending_change in [false, true] {
            let root = tempfile::tempdir()?;
            let map = fixtures(MIN_FILES);
            let mut metadata = proto::TreeState {
                pending_lfs_checkout: Some(vec![0xff]),
                ..Default::default()
            };
            save(
                root.path(),
                &mut metadata,
                map.all().data,
                Signature([1; 56]),
                false,
                false,
            );
            let (_, mut loaded) = load(root.path(), Signature([1; 56])).unwrap();
            loaded.merge_in(
                vec![(
                    RepoPathBuf::from_internal_string("dir-0/file-00000").unwrap(),
                    super::super::FileState::placeholder(),
                )],
                &HashSet::new(),
            );
            if pending_change {
                metadata.pending_lfs_checkout = Some(vec![42]);
            } else {
                fs::create_dir(root.path().join(DELTA_NAME))?;
            }
            let source = Signature([2; 56]);
            save(
                root.path(),
                &mut metadata,
                loaded.all().data,
                source,
                false,
                !pending_change,
            );
            let (actual, next) = load(root.path(), source).unwrap();
            assert_eq!(actual, metadata);
            assert_eq!(
                next.all().entries_to_proto(),
                loaded.all().entries_to_proto()
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn persisted_cache_tracks_source_identity_and_is_optional() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tree_state");
        fs::write(&path, b"source")?;
        let source = File::open(&path)?;
        let signature = super::signature(&source.metadata()?).unwrap();
        let map = fixtures(MIN_FILES);
        let mut metadata = proto::TreeState {
            sparse_patterns: Some(proto::SparsePatterns {
                prefixes: vec!["selected".to_owned()],
            }),
            ..Default::default()
        };
        save(
            root.path(),
            &mut metadata,
            map.all().data,
            signature,
            false,
            false,
        );
        let (actual, loaded) = load(root.path(), signature).unwrap();
        assert_eq!(actual, metadata);
        assert!(loaded.cached.is_some());
        assert!(!loaded.snapshot_validated);
        update_validation(root.path(), signature, true);
        assert!(load(root.path(), signature).unwrap().1.snapshot_validated);
        update_validation(root.path(), signature, false);
        assert!(!load(root.path(), signature).unwrap().1.snapshot_validated);
        assert_eq!(
            loaded.all().entries_to_proto(),
            map.all().entries_to_proto()
        );
        assert_eq!(
            sparse(root.path(), signature).unwrap().sparse_patterns,
            metadata.sparse_patterns
        );
        let modified = source.metadata()?.modified()?;
        let mut replacement = tempfile::NamedTempFile::new_in(root.path())?;
        replacement.write_all(b"source")?;
        replacement
            .as_file()
            .set_times(fs::FileTimes::new().set_modified(modified))?;
        replacement.persist(&path)?;
        let new_signature = super::signature(&fs::metadata(&path)?).unwrap();
        assert!(signature != new_signature);
        assert!(load(root.path(), new_signature).is_none());
        assert!(sparse(root.path(), new_signature).is_none());
        fs::remove_file(root.path().join(NAME))?;
        fs::create_dir(root.path().join(NAME))?;
        save(
            root.path(),
            &mut metadata,
            map.all().data,
            new_signature,
            false,
            false,
        );
        assert!(load(root.path(), new_signature).is_none());
        assert_eq!(fs::read(path)?, b"source");
        Ok(())
    }
}
