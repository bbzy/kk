// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Immutable binary arenas. References are segment numbers and byte offsets,
//! never process pointers. Loading reads bytes, not graph objects.

use std::io;
use std::sync::Arc;

pub(super) const ORDINARY: u64 = 1 << 63;
const OFFSET_BITS: u32 = 48;
const OFFSET_MASK: u64 = (1 << OFFSET_BITS) - 1;

pub(super) fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid compressed topology")
}

pub(super) fn u32_at(bytes: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .ok_or_else(invalid)?
            .try_into()
            .unwrap(),
    ))
}

pub(super) fn u64_at(bytes: &[u8], offset: usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(
        bytes
            .get(offset..offset + 8)
            .ok_or_else(invalid)?
            .try_into()
            .unwrap(),
    ))
}

pub(super) fn segment(reference: u64) -> usize {
    (reference >> OFFSET_BITS) as usize
}

#[derive(Clone, Default)]
pub(super) struct Segment {
    pub dag: Arc<Vec<u8>>,
    pub chains: Arc<Vec<u8>>,
    pub digests: Option<([u8; 64], [u8; 64])>,
}

#[derive(Clone, Default)]
pub(super) struct Storage {
    pub segments: Vec<Segment>,
}

impl Storage {
    pub fn begin(&mut self) -> io::Result<()> {
        if self.segments.len() >= 0x8000 {
            return Err(invalid());
        }
        self.segments.push(Segment {
            dag: Arc::new(vec![0; 8]),
            chains: Arc::new(vec![0; 8]),
            digests: None,
        });
        Ok(())
    }

    pub fn read(&self, chains: bool, reference: u64, length: usize) -> io::Result<&[u8]> {
        if reference == 0 || reference & ORDINARY != 0 {
            return Err(invalid());
        }
        let data = self.segments.get(segment(reference)).ok_or_else(invalid)?;
        let data = if chains { &data.chains } else { &data.dag };
        let offset = (reference & OFFSET_MASK) as usize;
        if offset < 8 || !offset.is_multiple_of(8) {
            return Err(invalid());
        }
        data.get(offset..offset.checked_add(length).ok_or_else(invalid)?)
            .ok_or_else(invalid)
    }

    pub fn append(&mut self, chains: bool, bytes: &[u8]) -> io::Result<u64> {
        let id = self.segments.len().checked_sub(1).ok_or_else(invalid)?;
        let data = &mut self.segments[id];
        let data = Arc::make_mut(if chains {
            &mut data.chains
        } else {
            &mut data.dag
        });
        let offset = data.len().next_multiple_of(8);
        let end = offset.checked_add(bytes.len()).ok_or_else(invalid)?;
        if end as u64 > OFFSET_MASK {
            return Err(invalid());
        }
        data.resize(offset, 0);
        data.extend_from_slice(bytes);
        Ok(((id as u64) << OFFSET_BITS) | offset as u64)
    }

    /// Copy an old directory block once; subsequent writes in this unpublished
    /// segment can update that private block directly.
    pub fn directory_set(&mut self, root: u64, pos: u32, value: u64) -> io::Result<u64> {
        self.set_level(root, pos, value, 3)
    }

    fn set_level(&mut self, root: u64, pos: u32, value: u64, level: u32) -> io::Result<u64> {
        let slot = ((pos >> (8 * level)) & 255) as usize;
        let reference = if root != 0 && segment(root) == self.segments.len() - 1 {
            self.read(false, root, 2048)?;
            root
        } else {
            let bytes = if root == 0 {
                vec![0; 2048]
            } else {
                self.read(false, root, 2048)?.to_vec()
            };
            self.append(false, &bytes)?
        };
        let value = if level == 0 {
            value
        } else {
            let child = u64_at(self.read(false, reference, 2048)?, slot * 8)?;
            self.set_level(child, pos, value, level - 1)?
        };
        let offset = (reference & OFFSET_MASK) as usize + slot * 8;
        Arc::make_mut(&mut self.segments.last_mut().unwrap().dag)[offset..offset + 8]
            .copy_from_slice(&value.to_le_bytes());
        Ok(reference)
    }

    pub fn directory_get(&self, mut root: u64, pos: u32) -> io::Result<u64> {
        for level in (0..4).rev() {
            root = u64_at(
                self.read(false, root, 2048)?,
                ((pos >> (8 * level)) & 255) as usize * 8,
            )?;
        }
        if root == 0 {
            return Err(invalid());
        }
        Ok(root)
    }
}
