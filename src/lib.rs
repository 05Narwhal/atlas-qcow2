// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! QEMU qcow2 disk images, versions 2 and 3.
//!
//! [`Qcow2`] presents the guest disk of an image as a
//! [`BlockSource`](atlas_fs_core::io::block::BlockSource), and as a
//! [`BlockTarget`](atlas_fs_core::io::block::BlockTarget) when it was opened
//! for writing.
//!
//! Reading: the header and its extensions, L1 and L2 tables (including
//! extended L2 with subclusters), zero clusters, compressed clusters (zlib
//! and zstd), backing files read through the chain, and the list of internal
//! snapshots (the active state is what opens). Encrypted images and images
//! with an external data file are refused.
//!
//! Writing: allocate on write. A new cluster is counted in the refcounts
//! first, the data is written next and the table entry last, so a crash
//! leaves leaked clusters at worst and never a table that points at a
//! cluster nobody counted. A cluster shared with a snapshot, a compressed
//! cluster and a cluster that only the backing file has are copied before
//! they change. Images with a bitmaps extension, the corrupt bit or a dirty
//! image whose refcounts are behind its tables are refused for writing.
//!
//! ```no_run
//! use std::path::Path;
//!
//! use atlas_fs_core::io::block::BlockSource;
//!
//! # fn main() -> Result<(), atlas_fs_core::error::Error> {
//! let disk = atlas_qcow2::open(Path::new("disk.qcow2"))?;
//! println!("{} bytes of disk", disk.len());
//! # Ok(())
//! # }
//! ```
#![doc = include_str!("../docs/guide.md")]
#![forbid(unsafe_code)]
// On-disk bytes are hostile. These lints make the usual ways of trusting
// them (unchecked indexing, arithmetic and casts, panicking shortcuts) fail
// the clippy gate. Unit tests are exempt.
#![warn(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::unwrap_used
)]
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

mod check;
mod create;
mod header;
mod image;
mod link;
mod num;
mod refcount;
mod snapshot;
mod write;

#[cfg(test)]
mod cut_tests;
#[cfg(test)]
mod tests;

pub use check::CheckReport;
pub use create::{CreateOptions, create};
pub use header::{Compression, Header};
pub use image::{Qcow2, open, open_for_writing};
pub use snapshot::Snapshot;

mod capabilities;
pub use capabilities::CAPABILITIES;
