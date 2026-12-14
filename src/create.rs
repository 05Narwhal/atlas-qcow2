// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

// Values that come from the disk go through `num::{add, sub, mul}`. What is
// left in this file is division and remainder by the cluster size (a power of
// two the header check allows, never zero) and counters bounded by the length
// of a buffer.
#![allow(clippy::arithmetic_side_effects)]

//! Making a new, empty image.

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::BlockTarget;

use crate::header::{MAX_CLUSTER_BITS, MIN_CLUSTER_BITS};
use crate::num::{add, bad, mul, put32, put64, to_u32, to_usize};
use crate::refcount::store_entry;

/// What a new image looks like.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    /// Size of the guest disk in bytes.
    pub size: u64,
    /// log2 of the cluster size (16 for 64 KiB, qemu's default).
    pub cluster_bits: u32,
    /// 2 or 3.
    pub version: u32,
    /// log2 of the refcount width in bits (4 for 16 bits); version 3 only.
    pub refcount_order: u32,
    /// The backing file's name, stored as given.
    pub backing_file: Option<String>,
    /// The backing file's format (`raw` or `qcow2`).
    pub backing_format: Option<String>,
}

impl CreateOptions {
    /// A version 3 image of `size` bytes with 64 KiB clusters.
    #[must_use]
    pub fn new(size: u64) -> Self {
        Self {
            size,
            cluster_bits: 16,
            version: 3,
            refcount_order: 4,
            backing_file: None,
            backing_format: None,
        }
    }
}

/// Writes an empty image into `target`, which is made as long as the
/// image's metadata needs. Every cluster of the disk reads as zeros (or as
/// the backing file's data).
pub fn create(target: &dyn BlockTarget, options: &CreateOptions) -> Result<()> {
    if !(MIN_CLUSTER_BITS..=MAX_CLUSTER_BITS).contains(&options.cluster_bits) {
        return Err(Error::unsupported("that cluster size"));
    }
    if options.version != 2 && options.version != 3 {
        return Err(Error::unsupported("that qcow2 version"));
    }
    let order = if options.version == 3 {
        options.refcount_order
    } else {
        4
    };
    if order > 6 {
        return Err(Error::unsupported("that refcount width"));
    }
    let size = 1u64 << options.cluster_bits;
    let l2_entries = size / 8;
    let l1_entries = options.size.div_ceil(mul(l2_entries, size)?);
    let l1_clusters = mul(l1_entries, 8)?.div_ceil(size).max(1);
    let total = add(3, l1_clusters)?;
    let rc_entries = mul(size, 8)? >> order;
    if total > rc_entries {
        return Err(Error::unsupported(
            "a disk this large for so small a cluster",
        ));
    }
    target.set_len(mul(total, size)?)?;
    let zeros = vec![0u8; to_usize(size)?];
    for cluster in 0..total {
        target.write_at(mul(cluster, size)?, &zeros)?;
    }

    // The header, then the extension and the backing name in the same cluster.
    let mut head = vec![0u8; to_usize(size)?];
    head.get_mut(..4)
        .ok_or_else(|| bad("header"))?
        .copy_from_slice(b"QFI\xfb");
    put32(&mut head, 4, options.version)?;
    put32(&mut head, 20, options.cluster_bits)?;
    put64(&mut head, 24, options.size)?;
    put32(&mut head, 36, to_u32(l1_entries)?)?;
    put64(&mut head, 40, mul(3, size)?)?;
    put64(&mut head, 48, size)?;
    put32(&mut head, 56, 1)?;
    let mut at: usize = 72;
    if options.version == 3 {
        put32(&mut head, 96, order)?;
        put32(&mut head, 100, 112)?;
        at = 112;
        if let Some(format) = &options.backing_format {
            let bytes = format.as_bytes();
            put32(&mut head, at, 0xE279_2ACA)?;
            put32(&mut head, at + 4, to_u32(bytes.len() as u64)?)?;
            let end = at + 8 + bytes.len();
            head.get_mut(at + 8..end)
                .ok_or_else(|| bad("header"))?
                .copy_from_slice(bytes);
            at = to_usize(add(end as u64, 7)? & !7)?;
        }
        // The end of the extensions is eight zero bytes.
        at += 8;
    }
    if let Some(name) = &options.backing_file {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() > 1023 {
            return Err(Error::unsupported("that backing file name"));
        }
        let end = at + bytes.len();
        head.get_mut(at..end)
            .ok_or_else(|| bad("header"))?
            .copy_from_slice(bytes);
        put64(&mut head, 8, at as u64)?;
        put32(&mut head, 16, to_u32(bytes.len() as u64)?)?;
    }
    target.write_at(0, &head)?;

    // The refcount table, with one block (cluster 2) that counts everything.
    let mut table = vec![0u8; to_usize(size)?];
    put64(&mut table, 0, mul(2, size)?)?;
    target.write_at(size, &table)?;
    let mut block = vec![0u8; to_usize(size)?];
    for cluster in 0..total {
        store_entry(&mut block, cluster, order, 1)?;
    }
    target.write_at(mul(2, size)?, &block)?;
    target.flush()
}
