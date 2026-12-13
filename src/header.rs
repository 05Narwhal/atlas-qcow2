// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Julian A. Loy.

// Values that come from the disk go through `num::{add, sub, mul}`. What is
// left in this file is division and remainder by the cluster size (a power of
// two the header check allows, never zero) and counters bounded by the length
// of a buffer.
#![allow(clippy::arithmetic_side_effects)]

//! The qcow2 header, its extensions and the geometry that follows from it.

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};
use atlas_fs_core::io::block::BlockSource;

use crate::num::{add, bad, be32, be64, invalid, mul, to_usize};

/// `QFI\xfb`.
pub(crate) const MAGIC: [u8; 4] = *b"QFI\xfb";
/// Smallest and largest `cluster_bits` the format allows.
pub(crate) const MIN_CLUSTER_BITS: u32 = 9;
pub(crate) const MAX_CLUSTER_BITS: u32 = 21;
/// Largest L1 table this crate holds in memory (entries).
pub(crate) const MAX_L1_ENTRIES: u64 = 1 << 24;
/// Largest refcount table this crate holds in memory (bytes).
pub(crate) const MAX_RC_TABLE_BYTES: u64 = 1 << 26;
/// Longest backing file name.
pub(crate) const MAX_BACKING_NAME: u32 = 1023;

/// Incompatible feature bits.
pub(crate) const INCOMPAT_DIRTY: u64 = 1 << 0;
pub(crate) const INCOMPAT_CORRUPT: u64 = 1 << 1;
pub(crate) const INCOMPAT_EXTERNAL_DATA: u64 = 1 << 2;
pub(crate) const INCOMPAT_COMPRESSION: u64 = 1 << 3;
pub(crate) const INCOMPAT_EXTENDED_L2: u64 = 1 << 4;
/// Every incompatible bit this crate understands.
const INCOMPAT_KNOWN: u64 = INCOMPAT_DIRTY
    | INCOMPAT_CORRUPT
    | INCOMPAT_EXTERNAL_DATA
    | INCOMPAT_COMPRESSION
    | INCOMPAT_EXTENDED_L2;
/// Autoclear bit: persistent dirty bitmaps exist.
pub(crate) const AUTOCLEAR_BITMAPS: u64 = 1 << 0;

/// Header extension types.
const EXT_END: u32 = 0;
const EXT_BACKING_FORMAT: u32 = 0xE279_2ACA;
const EXT_BITMAPS: u32 = 0x2385_2875;
const EXT_EXTERNAL_DATA: u32 = 0x4441_5441;
/// Most header extensions read.
const MAX_EXTENSIONS: usize = 64;

/// How compressed clusters are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Raw deflate (no zlib header).
    Zlib,
    /// A zstd frame.
    Zstd,
}

/// What the header of an image says.
#[derive(Debug, Clone)]
pub struct Header {
    /// 2 or 3.
    pub version: u32,
    /// log2 of the cluster size.
    pub cluster_bits: u32,
    /// Size of the guest disk in bytes.
    pub size: u64,
    /// Entries of the active L1 table.
    pub l1_size: u32,
    /// Where the active L1 table is.
    pub l1_offset: u64,
    /// Where the refcount table is.
    pub refcount_table_offset: u64,
    /// Clusters of the refcount table.
    pub refcount_table_clusters: u32,
    /// Number of internal snapshots.
    pub snapshot_count: u32,
    /// Where the snapshot table is.
    pub snapshots_offset: u64,
    /// Incompatible feature bits.
    pub incompatible: u64,
    /// Compatible feature bits (bit 0: lazy refcounts).
    pub compatible: u64,
    /// Autoclear feature bits.
    pub autoclear: u64,
    /// log2 of the refcount width in bits.
    pub refcount_order: u32,
    /// Length of the header in bytes (72 for version 2).
    pub header_length: u32,
    /// How compressed clusters are stored.
    pub compression: Compression,
    /// The backing file's name, as stored.
    pub backing_file: Option<String>,
    /// The backing file's format, when the header names it.
    pub backing_format: Option<String>,
    /// A bitmaps extension is present.
    pub has_bitmaps: bool,
}

impl Header {
    /// The extended L2 feature (subclusters) is on.
    #[must_use]
    pub fn extended_l2(&self) -> bool {
        self.incompatible & INCOMPAT_EXTENDED_L2 != 0
    }

    /// The image was not closed cleanly by a writer using lazy refcounts.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.incompatible & INCOMPAT_DIRTY != 0
    }

    /// The cluster size in bytes.
    #[must_use]
    pub fn cluster_size(&self) -> u64 {
        1u64 << self.cluster_bits
    }
}

/// Sizes that follow from the header.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Geometry {
    pub cluster_bits: u32,
    pub cluster_size: u64,
    pub extended: bool,
    /// L2 entries per table.
    pub l2_entries: u64,
    /// Bytes of guest disk one L2 table covers.
    pub l2_span: u64,
    /// Bytes of one subcluster (the cluster size without extended L2).
    pub sub_size: u64,
    /// log2 of the refcount width in bits.
    pub refcount_order: u32,
    /// Refcount entries per refcount block.
    pub rc_entries: u64,
}

impl Geometry {
    pub(crate) fn new(header: &Header) -> Result<Self> {
        let cluster_size = header.cluster_size();
        let extended = header.extended_l2();
        let entry_bytes: u64 = if extended { 16 } else { 8 };
        let l2_entries = cluster_size / entry_bytes;
        let l2_span = mul(l2_entries, cluster_size)?;
        let sub_size = if extended {
            cluster_size / 32
        } else {
            cluster_size
        };
        let rc_entries = mul(cluster_size, 8)? >> header.refcount_order;
        Ok(Self {
            cluster_bits: header.cluster_bits,
            cluster_size,
            extended,
            l2_entries,
            l2_span,
            sub_size,
            refcount_order: header.refcount_order,
            rc_entries,
        })
    }
}

fn corrupt_at(offset: u64, kind: CorruptKind) -> Error {
    Error::Corrupt(Corruption::new(
        "qcow2 header",
        Location::Byte(offset),
        kind,
    ))
}

/// Reads and checks the header of the image in `src`.
pub(crate) fn parse(src: &dyn BlockSource) -> Result<Header> {
    let file_len = src.len();
    if file_len < 72 {
        return Err(corrupt_at(
            0,
            CorruptKind::Truncated {
                needed: 72,
                available: file_len,
            },
        ));
    }
    let mut fixed = [0u8; 112];
    let first = to_usize(file_len.min(112))?;
    src.read_at(0, fixed.get_mut(..first).ok_or_else(|| bad("header read"))?)?;
    if fixed.get(..4) != Some(&MAGIC[..]) {
        return Err(corrupt_at(
            0,
            CorruptKind::BadSignature {
                expected: u64::from(u32::from_be_bytes(MAGIC)),
                found: u64::from(be32(&fixed, 0)?),
            },
        ));
    }
    let version = be32(&fixed, 4)?;
    if version != 2 && version != 3 {
        return Err(Error::unsupported(format!("qcow2 version {version}")));
    }
    let backing_offset = be64(&fixed, 8)?;
    let backing_len = be32(&fixed, 16)?;
    let cluster_bits = be32(&fixed, 20)?;
    let size = be64(&fixed, 24)?;
    let crypt = be32(&fixed, 32)?;
    let l1_size = be32(&fixed, 36)?;
    let l1_offset = be64(&fixed, 40)?;
    let refcount_table_offset = be64(&fixed, 48)?;
    let refcount_table_clusters = be32(&fixed, 56)?;
    let snapshot_count = be32(&fixed, 60)?;
    let snapshots_offset = be64(&fixed, 64)?;
    if !(MIN_CLUSTER_BITS..=MAX_CLUSTER_BITS).contains(&cluster_bits) {
        return Err(invalid("cluster_bits", u64::from(cluster_bits)));
    }
    if crypt != 0 {
        return Err(Error::unsupported("an encrypted qcow2 image"));
    }
    let cluster_size = 1u64 << cluster_bits;

    let (incompatible, compatible, autoclear, refcount_order, header_length);
    let mut compression = Compression::Zlib;
    if version == 3 {
        if file_len < 104 {
            return Err(corrupt_at(
                0,
                CorruptKind::Truncated {
                    needed: 104,
                    available: file_len,
                },
            ));
        }
        incompatible = be64(&fixed, 72)?;
        compatible = be64(&fixed, 80)?;
        autoclear = be64(&fixed, 88)?;
        refcount_order = be32(&fixed, 96)?;
        header_length = be32(&fixed, 100)?;
        if header_length < 104
            || !header_length.is_multiple_of(8)
            || u64::from(header_length) > cluster_size
        {
            return Err(invalid("header_length", u64::from(header_length)));
        }
        if refcount_order > 6 {
            return Err(invalid("refcount_order", u64::from(refcount_order)));
        }
        if incompatible & !INCOMPAT_KNOWN != 0 {
            return Err(Error::unsupported(format!(
                "qcow2 incompatible feature bits {:#x}",
                incompatible & !INCOMPAT_KNOWN
            )));
        }
        if incompatible & INCOMPAT_EXTERNAL_DATA != 0 {
            return Err(Error::unsupported(
                "a qcow2 image with an external data file",
            ));
        }
        if incompatible & INCOMPAT_COMPRESSION != 0 && header_length >= 105 {
            let kind = fixed.get(104).copied().unwrap_or(0);
            compression = match kind {
                0 => Compression::Zlib,
                1 => Compression::Zstd,
                other => return Err(invalid("compression_type", u64::from(other))),
            };
        }
    } else {
        incompatible = 0;
        compatible = 0;
        autoclear = 0;
        refcount_order = 4;
        header_length = 72;
    }

    // The tables must lie in the file and on cluster boundaries.
    for (name, offset) in [
        ("l1_table_offset", l1_offset),
        ("refcount_table_offset", refcount_table_offset),
    ] {
        if !offset.is_multiple_of(cluster_size) || offset < cluster_size {
            return Err(invalid(name, offset));
        }
    }
    if u64::from(l1_size) > MAX_L1_ENTRIES {
        return Err(invalid("l1_size", u64::from(l1_size)));
    }
    let table_bytes = mul(u64::from(refcount_table_clusters), cluster_size)?;
    if refcount_table_clusters == 0 || table_bytes > MAX_RC_TABLE_BYTES {
        return Err(invalid(
            "refcount_table_clusters",
            u64::from(refcount_table_clusters),
        ));
    }
    if add(refcount_table_offset, table_bytes)? > file_len {
        return Err(invalid("refcount_table_offset", refcount_table_offset));
    }
    let l1_end = add(l1_offset, mul(u64::from(l1_size), 8)?)?;
    if l1_end > file_len {
        return Err(invalid("l1_table_offset", l1_offset));
    }
    if size > 1 << 62 {
        return Err(invalid("size", size));
    }
    let mut header = Header {
        version,
        cluster_bits,
        size,
        l1_size,
        l1_offset,
        refcount_table_offset,
        refcount_table_clusters,
        snapshot_count,
        snapshots_offset,
        incompatible,
        compatible,
        autoclear,
        refcount_order,
        header_length,
        compression,
        backing_file: None,
        backing_format: None,
        has_bitmaps: false,
    };
    // The L1 table must reach every cluster of the disk.
    let geometry = Geometry::new(&header)?;
    let needed = size.div_ceil(geometry.l2_span);
    if u64::from(l1_size) < needed {
        return Err(invalid("l1_size", u64::from(l1_size)));
    }

    // The backing file's name.
    if backing_offset != 0 {
        if backing_len == 0 || backing_len > MAX_BACKING_NAME {
            return Err(invalid("backing_file_size", u64::from(backing_len)));
        }
        let end = add(backing_offset, u64::from(backing_len))?;
        if backing_offset < u64::from(header_length) || end > file_len {
            return Err(invalid("backing_file_offset", backing_offset));
        }
        let mut raw = vec![0u8; to_usize(u64::from(backing_len))?];
        src.read_at(backing_offset, &mut raw)?;
        header.backing_file = Some(String::from_utf8_lossy(&raw).into_owned());
    }

    // The extensions follow the header, inside the first cluster.
    if version == 3 {
        let area_end = cluster_size.min(file_len);
        let mut at = u64::from(header_length);
        for _ in 0..MAX_EXTENSIONS {
            if add(at, 8)? > area_end {
                break;
            }
            let mut head = [0u8; 8];
            src.read_at(at, &mut head)?;
            let kind = be32(&head, 0)?;
            let len = u64::from(be32(&head, 4)?);
            if kind == EXT_END {
                break;
            }
            let data = add(at, 8)?;
            let end = add(data, len)?;
            if end > area_end {
                return Err(invalid("header extension length", len));
            }
            match kind {
                EXT_BACKING_FORMAT if len <= 64 => {
                    let mut raw = vec![0u8; to_usize(len)?];
                    src.read_at(data, &mut raw)?;
                    header.backing_format = Some(String::from_utf8_lossy(&raw).into_owned());
                }
                EXT_BITMAPS => header.has_bitmaps = true,
                EXT_EXTERNAL_DATA => {
                    return Err(Error::unsupported(
                        "a qcow2 image with an external data file",
                    ));
                }
                _ => {}
            }
            at = add(data, mul(len.div_ceil(8), 8)?)?;
        }
    }
    if header.autoclear & AUTOCLEAR_BITMAPS != 0 {
        header.has_bitmaps = true;
    }
    Ok(header)
}
