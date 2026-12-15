// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.
//! What this crate can do, as data (Y5 A1). The README table is generated from it;
//! `tests/capabilities.rs` fails when the two drift apart.

use atlas_fs_core::capability::{Capabilities, Cell, Feature as F, Kind, Level as L};

const QCOW2_READ: &[Cell] = &[
    Cell::new(F::Browse, L::GeneratedImages).proof("release:qcow2"),
    Cell::new(F::DynamicImage, L::GeneratedImages).proof("release:qcow2"),
];

const QCOW2_WRITE: &[Cell] = &[
    Cell::new(F::Overwrite, L::GeneratedImages)
        .proof("release:qcow2")
        .note("qemu-img check: no corruption"),
    Cell::new(F::CrashSafety, L::Partial)
        .proof("release:qcow2")
        .note("qemu-img check reports leaks only after cuts (exit 3), as qemu's own writers do"),
];

/// What this crate reads and writes, per feature, and how each is known.
pub const CAPABILITIES: &[Capabilities] =
    &[
        Capabilities::new("qcow2", "QEMU qcow2", Kind::Image, QCOW2_READ, QCOW2_WRITE)
            .crate_name("atlas-qcow2"),
    ];
