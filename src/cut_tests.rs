// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Crash cuts: each operation is run again with the power cut after every
//! write it makes (up to a bound), in each way a cut can go. What is left
//! must check without corruption, read without error, and hold the old bytes
//! everywhere the operation did not write. Leaked clusters are allowed.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use atlas_fs_core::io::block::{BlockSource, BlockTarget, MemSource, MemTarget};
use atlas_fs_core::testkit::{CutDevice, CutMode, cut_points};

use crate::{CreateOptions, Qcow2, create};

/// Most cut points tried per operation and mode.
const MAX_POINTS: u64 = 400;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// What an operation starts from: the image bytes and the disk under it.
#[derive(Clone)]
struct Start {
    image: Vec<u8>,
    backing: Option<Arc<dyn BlockSource>>,
}

fn fixture(name: &str) -> Start {
    let backing: Option<Arc<dyn BlockSource>> = match name {
        "over.qcow2" => Some(crate::open(&fixtures().join("v1.1_c65536.qcow2")).unwrap()),
        "overraw.qcow2" | "v2raw.qcow2" => Some(Arc::new(MemSource::new(
            std::fs::read(fixtures().join("base.raw")).unwrap(),
        ))),
        _ => None,
    };
    Start {
        image: std::fs::read(fixtures().join(name)).unwrap(),
        backing,
    }
}

fn disk(image: &[u8], backing: &Option<Arc<dyn BlockSource>>) -> Qcow2 {
    Qcow2::new(Arc::new(MemSource::new(image.to_vec())), backing.clone()).unwrap()
}

fn whole(image: &Qcow2) -> Vec<u8> {
    let mut bytes = vec![0u8; image.len() as usize];
    image.read_at(0, &mut bytes).unwrap();
    bytes
}

/// Runs `write` (a guest offset and its bytes) cut after each write.
fn cut_write(label: &str, start: &Start, at: u64, data: &[u8]) {
    let before = whole(&disk(&start.image, &start.backing));
    let dump = std::env::var("QCOW2_CUT_DIR").ok();
    let mut judged = 0u64;
    for mode in [CutMode::Fail, CutMode::DropSilently, CutMode::TearSector] {
        let run = |device: Arc<dyn BlockTarget>| -> atlas_fs_core::error::Result<()> {
            let image = Qcow2::new_writable(device, start.backing.clone())?;
            image.write_at(at, data)?;
            image.flush()
        };
        let counting = Arc::new(CutDevice::counting(Arc::new(MemTarget::new(
            start.image.clone(),
        ))));
        run(counting.clone()).unwrap_or_else(|e| panic!("{label}: the whole run failed: {e}"));
        let writes = counting.writes();
        let mut points = cut_points(writes);
        if points.len() as u64 > MAX_POINTS {
            let step = points.len() as u64 / MAX_POINTS + 1;
            points = points
                .iter()
                .enumerate()
                .filter(|(i, _)| (*i as u64).is_multiple_of(step))
                .map(|(_, p)| *p)
                .collect();
        }
        let all: Vec<u64> = if writes <= MAX_POINTS {
            (0..=writes).collect()
        } else {
            points
        };
        for after in all {
            let medium = Arc::new(MemTarget::new(start.image.clone()));
            let device = Arc::new(CutDevice::new(medium.clone(), after, mode));
            let _ = run(device);
            let left = medium.snapshot();
            let image = disk(&left, &start.backing);
            let report = image.check().unwrap();
            assert_eq!(
                report.corruption_count, 0,
                "{label} {mode:?} cut after {after}/{writes}: {report:?}"
            );
            let now = whole(&image);
            for (i, (a, b)) in before.iter().zip(&now).enumerate() {
                let inside = (i as u64) >= at && (i as u64) < at + data.len() as u64;
                assert!(
                    inside || a == b,
                    "{label} {mode:?} cut after {after}/{writes}: byte {i} outside the write changed"
                );
            }
            // The cut image opens for writing again, and a write on top works.
            let again = Qcow2::new_writable(
                Arc::new(MemTarget::new(left.clone())),
                start.backing.clone(),
            )
            .unwrap_or_else(|e| panic!("{label} {mode:?} cut after {after}: {e}"));
            again.write_at(at, data).unwrap();
            assert_eq!(again.check().unwrap().corruption_count, 0);
            let mut back = vec![0u8; data.len()];
            again.read_at(at, &mut back).unwrap();
            assert_eq!(back, data, "{label} {mode:?} cut after {after}");
            if let Some(dir) = dump
                .as_ref()
                .filter(|_| left.len() < 1_500_000 || after.is_multiple_of(10))
            {
                let dir = Path::new(dir);
                std::fs::create_dir_all(dir).unwrap();
                let name = format!("{label}_{mode:?}_{after}");
                std::fs::write(dir.join(format!("{name}.qcow2")), &left).unwrap();
            }
            judged += 1;
        }
    }
    assert!(judged > 0);
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8) | 1)
        .collect()
}

fn fresh(size: u64, bits: u32, order: u32) -> Vec<u8> {
    let target = MemTarget::new(Vec::new());
    let mut options = CreateOptions::new(size);
    options.cluster_bits = bits;
    options.refcount_order = order;
    create(&target, &options).unwrap();
    target.snapshot()
}

#[test]
fn cut_a_write_into_an_empty_image() {
    let start = Start {
        image: fresh(1 << 20, 9, 4),
        backing: None,
    };
    cut_write("fresh", &start, 1000, &pattern(5000, 3));
}

#[test]
fn cut_an_overwrite() {
    let mut start = Start {
        image: fresh(1 << 20, 9, 4),
        backing: None,
    };
    let image = {
        let target = Arc::new(MemTarget::new(start.image.clone()));
        let writer = Qcow2::new_writable(target.clone(), None).unwrap();
        writer.write_at(0, &pattern(40_000, 9)).unwrap();
        target.snapshot()
    };
    start.image = image;
    cut_write("overwrite", &start, 777, &pattern(9000, 5));
}

#[test]
fn cut_a_write_that_grows_the_refcount_structure() {
    // 512-byte clusters and 64-bit counts: a block covers 64 clusters and
    // the one-cluster table 64 blocks. Fill it up to the edge, then cross it.
    let target = Arc::new(MemTarget::new(fresh(8 << 20, 9, 6)));
    let writer = Qcow2::new_writable(target.clone(), None).unwrap();
    let mut at = 0u64;
    loop {
        {
            let st = writer.lock().unwrap();
            let blocks = st.rc_table.len() as u64;
            if st.hint >= (blocks - 1) * 64 + 56
                && st.rc_table.iter().filter(|&&e| e != 0).count() as u64 == blocks
            {
                break;
            }
        }
        writer.write_at(at, &pattern(512, 1)).unwrap();
        at += 512;
        assert!(at < 6 << 20, "never reached the edge of the table");
    }
    let start = Start {
        image: target.snapshot(),
        backing: None,
    };
    // The operation moves the refcount table.
    let probe = Qcow2::new_writable(Arc::new(MemTarget::new(start.image.clone())), None).unwrap();
    let table = probe.lock().unwrap().rc_table_offset;
    probe.write_at(7 << 20, &pattern(30 * 512, 7)).unwrap();
    assert_ne!(
        probe.lock().unwrap().rc_table_offset,
        table,
        "the table did not move"
    );
    cut_write("rcgrow", &start, 7 << 20, &pattern(30 * 512, 7));
}

#[test]
fn cut_a_write_into_a_compressed_cluster() {
    let start = fixture("comp_zlib512.qcow2");
    cut_write("compressed", &start, 512 * 3 + 100, &pattern(900, 11));
}

#[test]
fn cut_a_write_into_a_cluster_a_snapshot_shares() {
    let start = fixture("snap.qcow2");
    cut_write("snapshot", &start, 5_000, &pattern(20_000, 13));
}

#[test]
fn cut_a_partial_write_over_a_cluster_only_the_backing_has() {
    let start = fixture("over.qcow2");
    cut_write("backing", &start, 70_000, &pattern(3_000, 17));
    let start = fixture("overraw.qcow2");
    cut_write("backingraw", &start, 600_000, &pattern(3_000, 19));
}

#[test]
fn cut_a_partial_write_into_a_zero_cluster() {
    let start = fixture("v1.1_c4096.qcow2");
    cut_write("zero", &start, 300 * 1024 + 10, &pattern(2_000, 23));
}

#[test]
fn cut_a_write_that_copies_a_shared_l2_table() {
    let start = fixture("snaplast.qcow2");
    cut_write("sharedl2", &start, 1_000, &pattern(5_000, 29));
    let start = fixture("v2raw.qcow2");
    cut_write("v2backing", &start, 69_000, &pattern(6_000, 31));
}

#[test]
fn cut_a_write_into_an_extended_l2_image() {
    let start = fixture("ext2.qcow2");
    cut_write("extl2", &start, 2_500, &pattern(700, 37));
    cut_write("extl2b", &start, 100_000, &pattern(30_000, 41));
}
