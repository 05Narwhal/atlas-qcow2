// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Opens arbitrary bytes as a qcow2 image, reads, checks, and (when the
//! image opens for writing) writes as the rest of the input says, checking
//! after every few operations. A panic, a hang or a corruption that a clean
//! write caused is a finding.
//!
//! Input: two bytes with the image's length, the image, then the script, in
//! groups of seven bytes: an operation, an offset (4 bytes) and a length.

#![no_main]

use std::sync::Arc;

use atlas_fs_core::io::block::{BlockSource, BlockTarget, MemSource, MemTarget};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((head, rest)) = data.split_first_chunk::<2>() else {
        return;
    };
    let n = (usize::from(u16::from_le_bytes(*head)) << 4).min(rest.len());
    let (image, script) = rest.split_at(n);

    // Reading.
    if let Ok(disk) = atlas_qcow2::Qcow2::new(Arc::new(MemSource::new(image.to_vec())), None) {
        let size = disk.len();
        let _ = disk.check();
        let _ = disk.snapshots();
        for op in script.chunks_exact(7).take(16) {
            let at = if size == 0 {
                0
            } else {
                u64::from(u32::from_le_bytes([op[1], op[2], op[3], op[4]])) % size
            };
            let len = (usize::from(u16::from_le_bytes([op[5], op[6]])) % 8192).min((size - at) as usize);
            let mut buf = vec![0u8; len];
            let _ = disk.read_at(at, &mut buf);
        }
    }

    // Writing.
    let target = Arc::new(MemTarget::new(image.to_vec()));
    let as_target: Arc<dyn BlockTarget> = target.clone();
    let Ok(disk) = atlas_qcow2::Qcow2::new_writable(as_target, None) else {
        return;
    };
    let size = disk.len();
    if size == 0 {
        return;
    }
    let clean_before = disk.check().map(|r| r.corruption_count == 0).unwrap_or(false);
    for (i, op) in script.chunks_exact(7).take(64).enumerate() {
        let at = u64::from(u32::from_le_bytes([op[1], op[2], op[3], op[4]])) % size;
        let len = (usize::from(u16::from_le_bytes([op[5], op[6]])) % 20000).min((size - at) as usize);
        let mut buf = vec![op[0] | 1; len];
        if op[0] & 1 == 0 {
            let _ = disk.write_at(at, &buf);
        } else {
            let _ = disk.read_at(at, &mut buf);
        }
        if i % 8 == 7 && clean_before {
            // A writer that began on a sound image must leave one.
            if let Ok(report) = disk.check() {
                assert_eq!(report.corruption_count, 0, "{report:?}");
            }
        }
    }
});
