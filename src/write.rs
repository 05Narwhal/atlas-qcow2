// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

// Values that come from the disk go through `num::{add, sub, mul}`. What is
// left in this file is division and remainder by the cluster size (a power of
// two the header check allows, never zero) and counters bounded by the length
// of a buffer.
#![allow(clippy::arithmetic_side_effects)]

//! Writing: allocation, copy on write and the order of the writes.
//!
//! Every metadata change is written through, in an order that leaves leaked
//! clusters and nothing worse when the power goes: a cluster is counted
//! before it is used, its data is durable before the table entry that
//! reaches it, and a cluster is released only after the entry that
//! stopped reaching it is durable.

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::{BlockTarget, check_range};

use crate::header::INCOMPAT_DIRTY;
use crate::image::{COPIED, Map, OFFSET_MASK, Qcow2, State};
use crate::num::{add, bad, mul, put32, put64, round_up, sub, to_usize};

/// Most clusters an image may have, so that a damaged table cannot send the
/// allocator looking forever.
const MAX_CLUSTERS: u64 = 1 << 40;

/// An L2 entry to write once the data it reaches is durable.
struct Pending {
    l2: u64,
    index: u64,
    word: u64,
    /// The subcluster bitmap of an extended L2 entry (written with the word).
    bitmap: Option<u64>,
}

impl Pending {
    fn plain(l2: u64, index: u64, word: u64) -> Self {
        Self {
            l2,
            index,
            word,
            bitmap: None,
        }
    }
}

impl Qcow2 {
    /// Clears the dirty bit of a version 3 image.
    pub(crate) fn clear_dirty(&self) -> Result<()> {
        if self.header.version < 3 {
            return Ok(());
        }
        let target = self.writer()?;
        let value = self.header.incompatible & !INCOMPAT_DIRTY;
        target.write_at(72, &value.to_be_bytes())?;
        target.flush()
    }

    /// Makes the file reach the end of cluster `index`.
    fn ensure_len(&self, index: u64) -> Result<()> {
        let end = mul(add(index, 1)?, self.geo.cluster_size)?;
        if end > self.file.len() {
            self.writer()?.set_len(end)?;
        }
        Ok(())
    }

    /// Counts a free cluster and returns its offset.
    pub(crate) fn alloc_cluster(&self, st: &mut State) -> Result<u64> {
        let size = self.geo.cluster_size;
        let mut index = st.hint;
        loop {
            // Counts that keep every cluster up to the end of the file (and past
            // it) in use are damage, and growing the file to follow them would
            // allocate without end.
            if index > round_up(self.file.len(), size)? / size {
                return Err(bad("the reference counts reach past the end of the file"));
            }
            if index >= MAX_CLUSTERS {
                return Err(Error::NoSpace {
                    needed: 1,
                    free: 0,
                    what: "image full",
                });
            }
            if self.rc_block_of(st, index)?.is_some() {
                if self.rc_get(st, index)? == 0 {
                    self.ensure_len(index)?;
                    self.rc_set(st, index, 1)?;
                    st.hint = add(index, 1)?;
                    return mul(index, size);
                }
                index = add(index, 1)?;
                continue;
            }
            let block = index / self.geo.rc_entries;
            if block < st.rc_table.len() as u64 {
                self.install_block(st, index)?;
                index = add(index, 1)?;
            } else {
                self.grow_rc_table(st, add(block, 1)?)?;
            }
        }
    }

    /// Lets the free cluster `index` be the refcount block that covers it.
    fn install_block(&self, st: &mut State, index: u64) -> Result<()> {
        let target = self.writer()?;
        let size = self.geo.cluster_size;
        let mut bytes = vec![0u8; to_usize(size)?];
        self.put_entry(&mut bytes, index % self.geo.rc_entries, 1)?;
        self.ensure_len(index)?;
        let offset = mul(index, size)?;
        target.write_at(offset, &bytes)?;
        target.flush()?;
        let slot = index / self.geo.rc_entries;
        let mut raw = [0u8; 8];
        put64(&mut raw, 0, offset)?;
        target.write_at(add(st.rc_table_offset, mul(slot, 8)?)?, &raw)?;
        *st.rc_table
            .get_mut(to_usize(slot)?)
            .ok_or_else(|| bad("a refcount table slot"))? = offset;
        self.rc_remember(st, offset, bytes);
        target.flush()
    }

    /// Stores `value` as entry `within` of a refcount block held in memory.
    fn put_entry(&self, block: &mut [u8], within: u64, value: u64) -> Result<()> {
        crate::refcount::store_entry(block, within, self.geo.refcount_order, value)
    }

    /// Moves the refcount table to the end of the file with room for `need`
    /// entries, adding the blocks that cover the new area. The header's
    /// pointer to the table is the one write that makes the change real.
    fn grow_rc_table(&self, st: &mut State, need: u64) -> Result<()> {
        let target = self.writer()?;
        let size = self.geo.cluster_size;
        let per = size / 8;
        let entries = self.geo.rc_entries;
        let old_cap = st.rc_table.len() as u64;
        let mut cap = round_up(need.max(mul(old_cap, 2)?), per)?;
        let first = round_up(self.file.len(), size)? / size;
        // The table, then the blocks it needs, which count themselves.
        let (clusters, missing) = loop {
            let clusters = cap / per;
            if mul(clusters, size)? > crate::header::MAX_RC_TABLE_BYTES {
                return Err(Error::NoSpace {
                    needed: clusters,
                    free: 0,
                    what: "refcount table full",
                });
            }
            let mut missing: Vec<u64> = Vec::new();
            loop {
                let end = add(add(first, clusters)?, missing.len() as u64)?;
                let wanted: Vec<u64> = (first / entries..=sub(end, 1)? / entries)
                    .filter(|&b| {
                        st.rc_table
                            .get(usize::try_from(b).unwrap_or(usize::MAX))
                            .is_none_or(|&e| e & !0x1ff == 0)
                    })
                    .collect();
                if wanted.len() == missing.len() {
                    break;
                }
                missing = wanted;
            }
            match missing.last() {
                Some(&last) if last >= cap => cap = round_up(add(last, 1)?, per)?,
                _ => break (clusters, missing),
            }
        };
        let blocks_at = add(first, clusters)?;
        let end = add(blocks_at, missing.len() as u64)?;
        self.ensure_len(sub(end, 1)?)?;

        // The new table: the old entries, then the new blocks.
        let mut table = vec![0u8; to_usize(mul(clusters, size)?)?];
        for (slot, entry) in st.rc_table.iter().enumerate() {
            put64(&mut table, slot * 8, *entry)?;
        }
        let mut entries_new: Vec<u64> = st.rc_table.clone();
        entries_new.resize(to_usize(cap)?, 0);
        let mut blocks: Vec<(u64, Vec<u8>)> = Vec::new();
        for (k, &b) in missing.iter().enumerate() {
            let host = mul(add(blocks_at, k as u64)?, size)?;
            put64(&mut table, to_usize(mul(b, 8)?)?, host)?;
            *entries_new
                .get_mut(to_usize(b)?)
                .ok_or_else(|| bad("a refcount table slot"))? = host;
            let mut bytes = vec![0u8; to_usize(size)?];
            for c in first..end {
                if c / entries == b {
                    self.put_entry(&mut bytes, c % entries, 1)?;
                }
            }
            blocks.push((host, bytes));
        }
        for (host, bytes) in &blocks {
            target.write_at(*host, bytes)?;
        }
        let table_at = mul(first, size)?;
        target.write_at(table_at, &table)?;
        target.flush()?;

        // Clusters of the new area that an existing block covers.
        for c in first..end {
            if !missing.contains(&(c / entries)) {
                self.rc_set(st, c, 1)?;
            }
        }
        target.flush()?;

        // The commit: the header names the new table.
        let mut pointer = [0u8; 12];
        put64(&mut pointer, 0, table_at)?;
        put32(
            &mut pointer,
            8,
            u32::try_from(clusters).map_err(|_| bad("table size"))?,
        )?;
        target.write_at(48, &pointer)?;
        target.flush()?;

        let old_at = st.rc_table_offset;
        let old_clusters = u64::from(st.rc_table_clusters);
        st.rc_table = entries_new;
        st.rc_table_offset = table_at;
        st.rc_table_clusters = u32::try_from(clusters).map_err(|_| bad("table size"))?;
        for (host, bytes) in blocks {
            self.rc_remember(st, host, bytes);
        }
        for k in 0..old_clusters {
            self.release(st, add(old_at / size, k)?)?;
        }
        Ok(())
    }

    /// Drops one reference to cluster `index`.
    pub(crate) fn release(&self, st: &mut State, index: u64) -> Result<()> {
        let count = self.rc_get(st, index)?;
        if count == 0 {
            return Err(bad("a cluster is released more often than it is counted"));
        }
        self.rc_set(st, index, count - 1)?;
        if count == 1 {
            st.hint = st.hint.min(index);
        }
        Ok(())
    }

    /// Writes the L2 entry now, and in the cache. With extended L2 the entry
    /// is 16 bytes: the word and the subcluster bitmap, in one write.
    fn put_l2(&self, st: &mut State, l2: u64, entry: &Pending) -> Result<()> {
        let width: u64 = if self.geo.extended { 16 } else { 8 };
        let at = add(l2, mul(entry.index, width)?)?;
        let word = entry.word & (OFFSET_MASK | COPIED);
        let mut raw = [0u8; 16];
        put64(&mut raw, 0, word)?;
        put64(&mut raw, 8, entry.bitmap.unwrap_or(0))?;
        let used = raw
            .get(..to_usize(width)?)
            .ok_or_else(|| bad("an L2 entry"))?;
        self.writer()?.write_at(at, used)?;
        if let Some(table) = st.l2.get_mut(&l2) {
            let bytes = std::sync::Arc::make_mut(table);
            let from = to_usize(mul(entry.index, width)?)?;
            bytes
                .get_mut(from..from + used.len())
                .ok_or_else(|| bad("an L2 entry"))?
                .copy_from_slice(used);
        }
        Ok(())
    }

    /// An L2 table for `cluster` that this image alone reaches: made if it
    /// is missing, copied if a snapshot shares it. Returns its offset.
    fn ensure_l2(&self, st: &mut State, cluster: u64) -> Result<u64> {
        let target = self.writer()?;
        let size = self.geo.cluster_size;
        let slot = cluster / self.geo.l2_entries;
        let offset = self.l2_offset(st, cluster)?;
        let l1_at = add(self.header.l1_offset, mul(slot, 8)?)?;
        let write_l1 = |st: &mut State, value: u64| -> Result<()> {
            target.write_at(l1_at, &value.to_be_bytes())?;
            *st.l1
                .get_mut(to_usize(slot)?)
                .ok_or_else(|| bad("an L1 slot"))? = value;
            Ok(())
        };
        if offset == 0 {
            let table = self.alloc_cluster(st)?;
            target.write_at(table, &vec![0u8; to_usize(size)?])?;
            target.flush()?;
            write_l1(st, table | COPIED)?;
            st.l2
                .insert(table, std::sync::Arc::new(vec![0u8; to_usize(size)?]));
            return Ok(table);
        }
        match self.rc_get(st, offset / size)? {
            0 => Err(bad("an L2 table is not counted")),
            1 => Ok(offset),
            _ => {
                let old = self.l2_table(st, offset)?;
                let table = self.alloc_cluster(st)?;
                target.write_at(table, &old)?;
                target.flush()?;
                write_l1(st, table | COPIED)?;
                st.l2.insert(table, old);
                target.flush()?;
                self.release(st, offset / size)?;
                Ok(table)
            }
        }
    }

    /// Writes `segment` at `within` of guest cluster `cluster`. Entries to
    /// change afterwards go to `pending`, clusters to release to `frees`.
    fn write_cluster(
        &self,
        st: &mut State,
        cluster: u64,
        within: u64,
        segment: &[u8],
        pending: &mut Vec<Pending>,
        frees: &mut Vec<u64>,
    ) -> Result<()> {
        let target = self.writer()?;
        let size = self.geo.cluster_size;
        let size_bytes = to_usize(size)?;
        let l2 = self.ensure_l2(st, cluster)?;
        let index = cluster % self.geo.l2_entries;
        let map = self.resolve(st, cluster)?;
        if self.geo.extended {
            return self.write_extended(
                st,
                cluster,
                within,
                segment,
                (l2, index),
                map,
                pending,
                frees,
            );
        }
        let full = segment.len() == size_bytes;
        let guest = mul(cluster, size)?;
        let from = to_usize(within)?;

        // The cluster's whole new content, unless the write is all of it.
        let content = |old: Option<Vec<u8>>| -> Result<Vec<u8>> {
            if full {
                return Ok(segment.to_vec());
            }
            let mut bytes = match old {
                Some(bytes) => bytes,
                None => vec![0u8; size_bytes],
            };
            bytes
                .get_mut(from..from + segment.len())
                .ok_or_else(|| bad("a write past its cluster"))?
                .copy_from_slice(segment);
            Ok(bytes)
        };
        let from_backing = || -> Result<Vec<u8>> {
            let mut bytes = vec![0u8; size_bytes];
            if let Some(backing) = &self.backing {
                let take = to_usize(backing.len().saturating_sub(guest).min(size))?;
                if let Some(head) = bytes.get_mut(..take)
                    && !head.is_empty()
                {
                    backing.read_at(guest, head)?;
                }
            }
            Ok(bytes)
        };
        let new_cluster = |st: &mut State, bytes: &[u8]| -> Result<u64> {
            let host = self.alloc_cluster(st)?;
            target.write_at(host, bytes)?;
            Ok(host)
        };

        match map {
            Map::Data(host) => {
                match self.rc_get(st, host / size)? {
                    0 => return Err(bad("a data cluster is not counted")),
                    1 => {
                        self.ensure_len(host / size)?;
                        return target.write_at(add(host, within)?, segment);
                    }
                    _ => {}
                }
                // Shared with a snapshot: the write goes to a copy.
                let bytes = if full {
                    Vec::new()
                } else {
                    let mut old = vec![0u8; size_bytes];
                    self.read_host(host, &mut old)?;
                    old
                };
                let bytes = content(Some(bytes))?;
                let new = new_cluster(st, &bytes)?;
                pending.push(Pending::plain(l2, index, new | COPIED));
                frees.push(host / size);
            }
            Map::Zero(host) => {
                if host != 0 && self.rc_get(st, host / size)? == 1 {
                    let bytes = content(None)?;
                    target.write_at(host, &bytes)?;
                    pending.push(Pending::plain(l2, index, host | COPIED));
                    return Ok(());
                }
                let bytes = content(None)?;
                let new = new_cluster(st, &bytes)?;
                pending.push(Pending::plain(l2, index, new | COPIED));
                if host != 0 {
                    frees.push(host / size);
                }
            }
            Map::Unallocated => {
                let old = if full { None } else { Some(from_backing()?) };
                let bytes = content(old)?;
                let new = new_cluster(st, &bytes)?;
                pending.push(Pending::plain(l2, index, new | COPIED));
            }
            Map::Compressed { host, len } => {
                let old = if full {
                    None
                } else {
                    Some(self.decompress(cluster, host, len)?.to_vec())
                };
                let bytes = content(old)?;
                let new = new_cluster(st, &bytes)?;
                pending.push(Pending::plain(l2, index, new | COPIED));
                let last = sub(add(host, len)?, 1)? / size;
                for c in host / size..=last {
                    frees.push(c);
                }
            }
            Map::Sub { .. } => return Err(bad("a subcluster entry in a plain image")),
        }
        Ok(())
    }

    /// A write into an image with extended L2: the cluster's whole current
    /// view (zeros, backing data and subclusters included) is read, the
    /// segment goes over it, and every subcluster becomes allocated. In place
    /// when this image alone has the cluster, in a new cluster otherwise.
    #[allow(clippy::too_many_arguments)]
    fn write_extended(
        &self,
        st: &mut State,
        cluster: u64,
        within: u64,
        segment: &[u8],
        (l2, index): (u64, u64),
        map: Map,
        pending: &mut Vec<Pending>,
        frees: &mut Vec<u64>,
    ) -> Result<()> {
        let target = self.writer()?;
        let size = self.geo.cluster_size;
        let size_bytes = to_usize(size)?;
        let from = to_usize(within)?;
        let mut bytes = vec![0u8; size_bytes];
        if segment.len() != size_bytes {
            self.read_part(map, cluster, 0, &mut bytes)?;
        }
        bytes
            .get_mut(from..from + segment.len())
            .ok_or_else(|| bad("a write past its cluster"))?
            .copy_from_slice(segment);
        let all = Some(0x0000_0000_ffff_ffff);
        if let Map::Sub { host, .. } = map
            && host != 0
        {
            match self.rc_get(st, host / size)? {
                0 => return Err(bad("a data cluster is not counted")),
                1 => {
                    self.ensure_len(host / size)?;
                    target.write_at(host, &bytes)?;
                    pending.push(Pending {
                        l2,
                        index,
                        word: host | COPIED,
                        bitmap: all,
                    });
                    return Ok(());
                }
                _ => frees.push(host / size),
            }
        }
        let new = self.alloc_cluster(st)?;
        target.write_at(new, &bytes)?;
        pending.push(Pending {
            l2,
            index,
            word: new | COPIED,
            bitmap: all,
        });
        if let Map::Compressed { host, len } = map {
            let last = sub(add(host, len)?, 1)? / size;
            for c in host / size..=last {
                frees.push(c);
            }
        }
        Ok(())
    }

    /// The writes of [`BlockTarget::write_at`], with the tables locked.
    fn write_locked(&self, st: &mut State, offset: u64, buf: &[u8]) -> Result<()> {
        let target = self.writer()?;
        let size = self.geo.cluster_size;
        let mut pending = Vec::new();
        let mut frees = Vec::new();
        let mut done = 0usize;
        while done < buf.len() {
            let pos = add(offset, done as u64)?;
            let cluster = pos / size;
            let within = pos % size;
            let take = to_usize((size - within).min((buf.len() - done) as u64))?;
            let segment = buf
                .get(done..done + take)
                .ok_or_else(|| bad("a write past its buffer"))?;
            self.write_cluster(st, cluster, within, segment, &mut pending, &mut frees)?;
            done += take;
        }
        if pending.is_empty() {
            return Ok(());
        }
        // Counts and data are durable before any entry reaches them.
        target.flush()?;
        for entry in &pending {
            self.put_l2(st, entry.l2, entry)?;
        }
        if !frees.is_empty() {
            target.flush()?;
            for index in frees {
                self.release(st, index)?;
            }
        }
        Ok(())
    }
}

impl BlockTarget for Qcow2 {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let target = self.writer()?;
        check_range(offset, buf.len(), self.header.size)?;
        if buf.is_empty() {
            return Ok(());
        }
        let _ = target;
        let mut st = self.lock()?;
        self.write_locked(&mut st, offset, buf)
    }

    fn flush(&self) -> Result<()> {
        self.writer()?.flush()
    }
}
