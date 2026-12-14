// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

// Values that come from the disk go through `num::{add, sub, mul}`. What is
// left in this file is division and remainder by the cluster size (a power of
// two the header check allows, never zero) and counters bounded by the length
// of a buffer.
#![allow(clippy::arithmetic_side_effects)]

//! A consistency check: every reference to a cluster is counted again from
//! the tables and compared with the reference counts the image stores.

use atlas_fs_core::error::Result;

use crate::image::{COMPRESSED, COPIED, Map, OFFSET_MASK, Qcow2, State};
use crate::num::{add, be64, mul, sub, to_usize};

/// Most corruption messages kept.
const MAX_MESSAGES: usize = 64;

/// What [`Qcow2::check`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Damage: a cluster used more often than it is counted, a table entry
    /// that points outside the file, a wrong "copied" flag. At most 64 are
    /// listed; `corruption_count` has them all.
    pub corruptions: Vec<String>,
    /// How many corruptions there were.
    pub corruption_count: u64,
    /// Clusters counted more often than they are used. Harmless: they are
    /// lost space, which `qemu-img check -r leaks` gives back.
    pub leaked_clusters: u64,
    /// Clusters the tables reach (each once).
    pub clusters_in_use: u64,
}

impl CheckReport {
    /// No corruption and no leak.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.corruption_count == 0 && self.leaked_clusters == 0
    }

    fn corrupt(&mut self, message: String) {
        self.corruption_count = self.corruption_count.saturating_add(1);
        if self.corruptions.len() < MAX_MESSAGES {
            self.corruptions.push(message);
        }
    }
}

/// The clusters referenced, one entry per reference.
struct Refs {
    list: Vec<u64>,
    /// L2 entries looked at so far.
    visited: u64,
}

/// Most references and L2 entries one check follows; a damaged table can
/// point many L1 entries at one L2 table, and the check must end.
const MAX_REFS: usize = 1 << 24;
const MAX_VISITED: u64 = 1 << 27;

impl Qcow2 {
    /// Counts the references to every cluster from the header, the tables
    /// and the snapshots, and compares them with the stored counts.
    pub fn check(&self) -> Result<CheckReport> {
        let mut st = self.lock()?;
        let mut report = CheckReport::default();
        let size = self.geo.cluster_size;
        let file_len = self.file.len();
        let mut refs = Refs {
            list: vec![0],
            visited: 0,
        };

        // The refcount table and its blocks.
        let table_at = st.rc_table_offset;
        for k in 0..u64::from(self.rc_table_clusters(&st)) {
            refs.list.push(add(table_at / size, k)?);
        }
        for slot in 0..st.rc_table.len() as u64 {
            let entry = st.rc_table.get(to_usize(slot)?).copied().unwrap_or(0);
            let offset = entry & !0x1ff;
            if entry & 0x1ff != 0 {
                report.corrupt(format!("refcount table entry {slot} has reserved bits set"));
            }
            if offset == 0 {
                continue;
            }
            if !offset.is_multiple_of(size) || add(offset, size)? > file_len {
                report.corrupt(format!("refcount block {slot} lies outside the file"));
                continue;
            }
            refs.list.push(offset / size);
        }

        // The active tables, then every snapshot's.
        self.walk_l1(&mut st, &mut refs, &mut report, None)?;
        let snapshots = match self.snapshots() {
            Ok(list) => list,
            Err(error) => {
                report.corrupt(format!("the snapshot table is damaged: {error}"));
                Vec::new()
            }
        };
        if !snapshots.is_empty() {
            let end = self.snapshot_table_end(&snapshots)?;
            let first = self.header.snapshots_offset / size;
            let last = sub(end, 1)? / size;
            for c in first..=last {
                refs.list.push(c);
            }
        }
        for snapshot in &snapshots {
            let l1 = self.snapshot_l1(snapshot.l1_offset, snapshot.l1_size, &mut report);
            if let Some(l1) = l1 {
                self.walk_l1(
                    &mut st,
                    &mut refs,
                    &mut report,
                    Some((snapshot.l1_offset, l1)),
                )?;
            }
        }

        // Compare.
        refs.list.sort_unstable();
        let mut counts: Vec<(u64, u64)> = Vec::new();
        for &c in &refs.list {
            match counts.last_mut() {
                Some((last, n)) if *last == c => *n = n.saturating_add(1),
                _ => counts.push((c, 1)),
            }
        }
        report.clusters_in_use = counts.len() as u64;
        for &(cluster, used) in &counts {
            let stored = self.rc_get(&mut st, cluster)?;
            if stored < used {
                report.corrupt(format!(
                    "cluster {cluster} is counted {stored} times and used {used} times"
                ));
            } else if stored > used {
                report.leaked_clusters = report.leaked_clusters.saturating_add(1);
            }
        }
        // Counted clusters nothing uses.
        let blocks = st.rc_table.len() as u64;
        for slot in 0..blocks {
            let first = mul(slot, self.geo.rc_entries)?;
            if self.rc_block_of(&st, first).ok().flatten().is_none() {
                continue;
            }
            for within in 0..self.geo.rc_entries {
                let cluster = add(first, within)?;
                if self.rc_get(&mut st, cluster)? != 0
                    && counts.binary_search_by_key(&cluster, |&(c, _)| c).is_err()
                {
                    report.leaked_clusters = report.leaked_clusters.saturating_add(1);
                }
            }
        }
        Ok(report)
    }

    /// A snapshot's L1 table, or `None` (and a corruption) when it cannot be
    /// read.
    fn snapshot_l1(&self, offset: u64, entries: u32, report: &mut CheckReport) -> Option<Vec<u64>> {
        let size = self.geo.cluster_size;
        let bytes = u64::from(entries).checked_mul(8)?;
        let in_file = offset
            .checked_add(bytes)
            .is_some_and(|end| end <= self.file.len());
        if !offset.is_multiple_of(size)
            || !in_file
            || u64::from(entries) > crate::header::MAX_L1_ENTRIES
        {
            report.corrupt(format!(
                "a snapshot's L1 table at {offset} lies outside the file"
            ));
            return None;
        }
        let mut raw = vec![0u8; usize::try_from(bytes).ok()?];
        self.file.read_at(offset, &mut raw).ok()?;
        let (words, _) = raw.as_chunks::<8>();
        Some(words.iter().map(|w| u64::from_be_bytes(*w)).collect())
    }

    /// Counts what the active L1 table (`None`) or a snapshot's reaches.
    fn walk_l1(
        &self,
        st: &mut State,
        refs: &mut Refs,
        report: &mut CheckReport,
        snapshot: Option<(u64, Vec<u64>)>,
    ) -> Result<()> {
        let size = self.geo.cluster_size;
        let file_len = self.file.len();
        let (l1_at, l1): (u64, Vec<u64>) = match snapshot {
            Some((at, l1)) => (at, l1),
            None => (self.header.l1_offset, st.l1.clone()),
        };
        let active = l1_at == self.header.l1_offset;
        let table_clusters = mul(l1.len() as u64, 8)?.div_ceil(size);
        for k in 0..table_clusters {
            refs.list.push(add(l1_at / size, k)?);
        }
        for (slot, &entry) in l1.iter().enumerate() {
            let l2 = entry & OFFSET_MASK;
            if entry & !(OFFSET_MASK | COPIED) != 0 {
                report.corrupt(format!("L1 entry {slot} has reserved bits set"));
                continue;
            }
            if l2 == 0 {
                continue;
            }
            if !l2.is_multiple_of(size) || add(l2, size)? > file_len {
                report.corrupt(format!("L1 entry {slot} points outside the file"));
                continue;
            }
            refs.list.push(l2 / size);
            if active && entry & COPIED != 0 && self.rc_get(st, l2 / size)? != 1 {
                report.corrupt(format!(
                    "L1 entry {slot} is marked copied but its table is not counted once"
                ));
            }
            refs.visited = refs.visited.saturating_add(self.geo.l2_entries);
            if refs.visited > MAX_VISITED || refs.list.len() > MAX_REFS {
                return Err(atlas_fs_core::error::Error::unsupported(
                    "an image with too many references to check",
                ));
            }
            let table = self.l2_table(st, l2)?;
            let entry_bytes: usize = if self.geo.extended { 16 } else { 8 };
            for index in 0..self.geo.l2_entries {
                let at = to_usize(mul(index, entry_bytes as u64)?)?;
                let word = be64(&table, at)?;
                let bitmap = if self.geo.extended {
                    be64(&table, at + 8)?
                } else {
                    0
                };
                match self.decode(word, bitmap) {
                    Err(error) => {
                        report.corrupt(format!("L2 table {l2} entry {index}: {error}"));
                    }
                    Ok(Map::Unallocated) => {}
                    Ok(Map::Zero(host)) => {
                        if host != 0 {
                            self.note_data(st, refs, report, host, false)?;
                        }
                    }
                    Ok(Map::Data(host) | Map::Sub { host, .. }) => {
                        if host != 0 {
                            let copied = word & COPIED != 0 && word & COMPRESSED == 0;
                            self.note_data(st, refs, report, host, active && copied)?;
                        }
                    }
                    Ok(Map::Compressed { host, len }) => {
                        let first = host / size;
                        let last = sub(add(host, len)?, 1)? / size;
                        if host >= file_len {
                            report.corrupt(format!(
                                "L2 table {l2} entry {index}: a compressed cluster lies outside the file"
                            ));
                            continue;
                        }
                        for c in first..=last {
                            refs.list.push(c);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// One reference to a data cluster at `host`.
    fn note_data(
        &self,
        st: &mut State,
        refs: &mut Refs,
        report: &mut CheckReport,
        host: u64,
        copied: bool,
    ) -> Result<()> {
        if host >= self.file.len() {
            report.corrupt(format!("a data cluster at {host} lies outside the file"));
            return Ok(());
        }
        let cluster = host / self.geo.cluster_size;
        refs.list.push(cluster);
        if copied && self.rc_get(st, cluster)? != 1 {
            report.corrupt(format!(
                "the data cluster at {host} is marked copied but is not counted once"
            ));
        }
        Ok(())
    }
}
