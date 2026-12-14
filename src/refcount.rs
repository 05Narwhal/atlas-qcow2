// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

// Values that come from the disk go through `num::{add, sub, mul}`. What is
// left in this file is division and remainder by the cluster size (a power of
// two the header check allows, never zero) and counters bounded by the length
// of a buffer.
#![allow(clippy::arithmetic_side_effects)]

//! Reference counts: reading them, and changing one entry at a time.

use atlas_fs_core::error::Result;

use crate::image::{Qcow2, State};
use crate::num::{add, bad, mul, to_usize};

/// Refcount blocks kept in memory at most.
const MAX_CACHED_BLOCKS: usize = 256;
/// Bits 9 to 63 of a refcount table entry hold the offset of a block.
const BLOCK_MASK: u64 = !0x1ff;

impl Qcow2 {
    /// The offset of the refcount block that covers cluster `index`, or `None`
    /// when no block does.
    pub(crate) fn rc_block_of(&self, st: &State, index: u64) -> Result<Option<u64>> {
        let block = index / self.geo.rc_entries;
        let Some(&entry) = st.rc_table.get(to_usize(block)?) else {
            return Ok(None);
        };
        let offset = entry & BLOCK_MASK;
        if offset == 0 {
            return Ok(None);
        }
        let size = self.geo.cluster_size;
        if !offset.is_multiple_of(size) || add(offset, size)? > self.file.len() {
            return Err(bad("a refcount table entry points outside the file"));
        }
        Ok(Some(offset))
    }

    /// Makes sure the block at `offset` is in the cache.
    fn rc_load(&self, st: &mut State, offset: u64) -> Result<()> {
        if st.rc_blocks.contains_key(&offset) {
            return Ok(());
        }
        if st.rc_blocks.len() >= MAX_CACHED_BLOCKS {
            st.rc_blocks.clear();
        }
        let mut bytes = vec![0u8; to_usize(self.geo.cluster_size)?];
        self.file.read_at(offset, &mut bytes)?;
        st.rc_blocks.insert(offset, bytes);
        Ok(())
    }

    /// Where the entry for `index` sits inside its block: the byte, the shift
    /// of the entry in that byte and the width in bits.
    fn rc_place(&self, index: u64) -> Result<(usize, u32, u32)> {
        let width = 1u32 << self.geo.refcount_order;
        let within = index % self.geo.rc_entries;
        let bit = mul(within, u64::from(width))?;
        let byte = to_usize(bit / 8)?;
        let shift = u32::try_from(bit % 8).map_err(|_| bad("refcount shift"))?;
        Ok((byte, shift, width))
    }

    /// The reference count of cluster `index`; 0 when no block covers it.
    pub(crate) fn rc_get(&self, st: &mut State, index: u64) -> Result<u64> {
        let Some(offset) = self.rc_block_of(st, index)? else {
            return Ok(0);
        };
        self.rc_load(st, offset)?;
        let (byte, shift, width) = self.rc_place(index)?;
        let block = st
            .rc_blocks
            .get(&offset)
            .ok_or_else(|| bad("a refcount block vanished"))?;
        if width < 8 {
            let value = block
                .get(byte)
                .copied()
                .ok_or_else(|| bad("refcount index"))?;
            return Ok(u64::from((value >> shift) & ((1u8 << width) - 1)));
        }
        let count = to_usize(u64::from(width / 8))?;
        let end = add(byte as u64, count as u64)?;
        let raw = block
            .get(byte..to_usize(end)?)
            .ok_or_else(|| bad("refcount index"))?;
        let mut value = 0u64;
        for &b in raw {
            value = (value << 8) | u64::from(b);
        }
        Ok(value)
    }

    /// Sets the reference count of cluster `index` and writes the entry. The
    /// block covering it must exist.
    pub(crate) fn rc_set(&self, st: &mut State, index: u64, value: u64) -> Result<()> {
        let target = self.writer()?;
        let offset = self
            .rc_block_of(st, index)?
            .ok_or_else(|| bad("a cluster has no refcount block"))?;
        self.rc_load(st, offset)?;
        let (byte, shift, width) = self.rc_place(index)?;
        let max = if width >= 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        if value > max {
            return Err(bad("a reference count does not fit its width"));
        }
        let block = st
            .rc_blocks
            .get_mut(&offset)
            .ok_or_else(|| bad("a refcount block vanished"))?;
        let at = add(offset, byte as u64)?;
        if width < 8 {
            let cell = block.get_mut(byte).ok_or_else(|| bad("refcount index"))?;
            let mask = ((1u8 << width) - 1) << shift;
            let part = u8::try_from(value).map_err(|_| bad("refcount value"))? << shift;
            *cell = (*cell & !mask) | part;
            let stored = *cell;
            return target.write_at(at, &[stored]);
        }
        let count = to_usize(u64::from(width / 8))?;
        let end = add(byte as u64, count as u64)?;
        let raw = block
            .get_mut(byte..to_usize(end)?)
            .ok_or_else(|| bad("refcount index"))?;
        let bytes = value.to_be_bytes();
        let skip = bytes.len().saturating_sub(count);
        raw.copy_from_slice(bytes.get(skip..).ok_or_else(|| bad("refcount value"))?);
        let copy = raw.to_vec();
        target.write_at(at, &copy)
    }

    /// Puts a new refcount block into the cache (it was just written).
    pub(crate) fn rc_remember(&self, st: &mut State, offset: u64, bytes: Vec<u8>) {
        if st.rc_blocks.len() >= MAX_CACHED_BLOCKS {
            st.rc_blocks.clear();
        }
        st.rc_blocks.insert(offset, bytes);
    }
}

/// Stores `value` as entry `within` of the refcount block `block`, whose
/// entries are `1 << order` bits wide.
pub(crate) fn store_entry(block: &mut [u8], within: u64, order: u32, value: u64) -> Result<()> {
    let width = 1u32 << order;
    let bit = mul(within, u64::from(width))?;
    let byte = to_usize(bit / 8)?;
    if width < 8 {
        let shift = u32::try_from(bit % 8).map_err(|_| bad("shift"))?;
        let cell = block.get_mut(byte).ok_or_else(|| bad("refcount index"))?;
        let mask = ((1u16 << width) - 1) << shift;
        let part = u16::try_from(value).map_err(|_| bad("refcount value"))? << shift;
        let merged = (u16::from(*cell) & !mask) | part;
        *cell = u8::try_from(merged & 0xff).map_err(|_| bad("refcount value"))?;
        return Ok(());
    }
    let count = to_usize(u64::from(width / 8))?;
    let raw = block
        .get_mut(byte..add(byte as u64, count as u64).and_then(to_usize)?)
        .ok_or_else(|| bad("refcount index"))?;
    let bytes = value.to_be_bytes();
    raw.copy_from_slice(
        bytes
            .get(bytes.len().saturating_sub(count)..)
            .ok_or_else(|| bad("refcount value"))?,
    );
    Ok(())
}
