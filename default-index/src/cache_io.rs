// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Atomic publication for disposable index files. Authoritative stores keep
//! using the durable helpers in jj-local-util.

use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;

use blake2::Blake2b512;
use digest::Digest as _;
use tempfile::NamedTempFile;

const LINK_MAGIC: &[u8; 8] = b"KKIDX001";

pub(super) fn publish(temporary: NamedTempFile, path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    let expected = fs::read(temporary.path()).map(|bytes| Blake2b512::digest(bytes))?;
    match temporary.persist(path) {
        Ok(file) => Ok(file),
        Err(error) => {
            #[cfg(windows)]
            if fs::read(path).is_ok_and(|bytes| Blake2b512::digest(bytes) == expected) {
                return File::open(path);
            }
            Err(error.error)
        }
    }
}

pub(super) fn read_segment(path: &Path, expected: &[u8]) -> io::Result<Vec<u8>> {
    let bytes = fs::read(path)?;
    if Blake2b512::digest(&bytes).as_slice() != expected {
        return Err(invalid("index segment checksum mismatch"));
    }
    Ok(bytes)
}

pub(super) fn encode_link(operation: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut hash = Blake2b512::new();
    hash.update(operation);
    hash.update(payload);
    let mut bytes = Vec::with_capacity(72 + payload.len());
    bytes.extend_from_slice(LINK_MAGIC);
    bytes.extend_from_slice(&hash.finalize());
    bytes.extend_from_slice(payload);
    bytes
}

pub(super) fn decode_link<'a>(operation: &[u8], bytes: &'a [u8]) -> io::Result<&'a [u8]> {
    if bytes.len() < 72 || &bytes[..8] != LINK_MAGIC {
        return Err(invalid("invalid index link envelope"));
    }
    let mut hash = Blake2b512::new();
    hash.update(operation);
    hash.update(&bytes[72..]);
    if hash.finalize().as_slice() != &bytes[8..72] {
        return Err(invalid("index link checksum mismatch"));
    }
    Ok(&bytes[72..])
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn links_reject_torn_contents_and_other_operations() {
        let bytes = encode_link(b"operation-a", b"index mapping");
        assert_eq!(
            decode_link(b"operation-a", &bytes).unwrap(),
            b"index mapping"
        );
        assert!(decode_link(b"operation-b", &bytes).is_err());
        for length in 0..bytes.len() {
            assert!(decode_link(b"operation-a", &bytes[..length]).is_err());
        }
        for index in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[index] ^= 1;
            assert!(decode_link(b"operation-a", &changed).is_err());
        }
    }

    #[test]
    fn publish_replaces_whole_file_and_failed_publish_preserves_target() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("cache");
        fs::write(&target, b"old").unwrap();
        let mut file = NamedTempFile::new_in(directory.path()).unwrap();
        file.write_all(b"complete new cache").unwrap();
        publish(file, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"complete new cache");
        let file = NamedTempFile::new_in(directory.path()).unwrap();
        assert!(publish(file, &target.join("invalid")).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"complete new cache");
    }
    #[test]
    fn concurrent_publish_never_exposes_partial_contents() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("cache");
        fs::write(&target, vec![0; 8192]).unwrap();
        std::thread::scope(|scope| {
            for value in 1..=4 {
                let target = &target;
                scope.spawn(move || {
                    for _ in 0..16 {
                        let mut file = NamedTempFile::new_in(target.parent().unwrap()).unwrap();
                        file.write_all(&vec![value; 8192]).unwrap();
                        publish(file, target).unwrap();
                        let bytes = fs::read(target).unwrap();
                        assert_eq!(bytes.len(), 8192);
                        assert!(bytes.iter().all(|byte| *byte == bytes[0]));
                    }
                });
            }
        });
    }
}
