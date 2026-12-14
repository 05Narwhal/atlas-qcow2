// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! The table of internal snapshots.

use atlas_fs_core::error::Result;

use crate::image::Qcow2;
use crate::num::{add, bad_at, be16, be32, be64, round_up, to_usize};

/// Most snapshots read (the format's own limit).
const MAX_SNAPSHOTS: u32 = 65_536;
/// Bytes of a snapshot's fixed fields.
const FIXED: u64 = 40;
/// Longest extra data, id or name read.
const MAX_FIELD: u64 = 1 << 16;

/// An internal snapshot of an image. The image opens as its active state;
/// these are the states kept inside the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The snapshot's id string.
    pub id: String,
    /// Its name.
    pub name: String,
    /// When it was taken, in seconds since 1970.
    pub created: u64,
    /// Bytes of saved machine state.
    pub vm_state_size: u64,
    /// The disk size at that time, when the entry says.
    pub disk_size: Option<u64>,
    /// Entries of the snapshot's L1 table.
    pub l1_size: u32,
    /// Where its L1 table is.
    pub l1_offset: u64,
    /// Bytes the entry takes in the table (the next entry follows).
    pub(crate) entry_len: u64,
}

impl Qcow2 {
    /// The internal snapshots of the image, in table order.
    pub fn snapshots(&self) -> Result<Vec<Snapshot>> {
        let count = self.header.snapshot_count;
        if count == 0 {
            return Ok(Vec::new());
        }
        if count > MAX_SNAPSHOTS {
            return Err(bad_at(self.header.snapshots_offset, "too many snapshots"));
        }
        let file_len = self.file.len();
        let mut at = self.header.snapshots_offset;
        let mut out = Vec::new();
        for _ in 0..count {
            if add(at, FIXED)? > file_len {
                return Err(bad_at(
                    at,
                    "the snapshot table runs past the end of the file",
                ));
            }
            let mut fixed = [0u8; 40];
            self.file.read_at(at, &mut fixed)?;
            let l1_offset = be64(&fixed, 0)?;
            let l1_size = be32(&fixed, 8)?;
            let id_len = u64::from(be16(&fixed, 12)?);
            let name_len = u64::from(be16(&fixed, 14)?);
            let created = u64::from(be32(&fixed, 16)?);
            let vm_state = u64::from(be32(&fixed, 32)?);
            let extra_len = u64::from(be32(&fixed, 36)?);
            if extra_len > MAX_FIELD {
                return Err(bad_at(at, "a snapshot's extra data is too long"));
            }
            let strings = add(add(FIXED, extra_len)?, add(id_len, name_len)?)?;
            if add(at, strings)? > file_len {
                return Err(bad_at(
                    at,
                    "the snapshot table runs past the end of the file",
                ));
            }
            let mut extra = vec![0u8; to_usize(extra_len)?];
            self.file.read_at(add(at, FIXED)?, &mut extra)?;
            let mut text = vec![0u8; to_usize(add(id_len, name_len)?)?];
            self.file
                .read_at(add(add(at, FIXED)?, extra_len)?, &mut text)?;
            let (id, name) = text.split_at(to_usize(id_len)?);
            let (vm_state_size, disk_size) = if extra.len() >= 16 {
                (be64(&extra, 0)?, Some(be64(&extra, 8)?))
            } else {
                (vm_state, None)
            };
            let entry_len = round_up(strings, 8)?;
            out.push(Snapshot {
                id: String::from_utf8_lossy(id).into_owned(),
                name: String::from_utf8_lossy(name).into_owned(),
                created,
                vm_state_size,
                disk_size,
                l1_size,
                l1_offset,
                entry_len,
            });
            at = add(at, entry_len)?;
        }
        Ok(out)
    }

    /// The offset one past the snapshot table.
    pub(crate) fn snapshot_table_end(&self, snapshots: &[Snapshot]) -> Result<u64> {
        let mut at = self.header.snapshots_offset;
        for entry in snapshots {
            at = add(at, entry.entry_len)?;
        }
        Ok(at)
    }
}
