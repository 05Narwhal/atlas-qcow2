// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Julian A. Loy.

//! Unit tests: images made by [`create`], read and written in memory.

use std::sync::Arc;

use atlas_fs_core::io::block::{BlockSource, BlockTarget, MemTarget};

use crate::{CreateOptions, Qcow2, create};

/// A fresh empty image of `size` bytes with clusters of `1 << bits` bytes.
fn fresh(size: u64, bits: u32, version: u32, order: u32) -> Arc<MemTarget> {
    let target = Arc::new(MemTarget::new(Vec::new()));
    let mut options = CreateOptions::new(size);
    options.cluster_bits = bits;
    options.version = version;
    options.refcount_order = order;
    create(&*target, &options).unwrap();
    target
}

fn open_rw(target: &Arc<MemTarget>) -> Qcow2 {
    let as_target: Arc<dyn BlockTarget> = target.clone();
    Qcow2::new_writable(as_target, None).unwrap()
}

/// With `QCOW2_DUMP_DIR` set, keeps the image (and the raw disk it should
/// hold) for `qemu-img check` and `qemu-img compare`.
fn dump(name: &str, target: &MemTarget, raw: Option<&[u8]>) {
    let Ok(dir) = std::env::var("QCOW2_DUMP_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{name}.qcow2")), target.snapshot()).unwrap();
    if let Some(raw) = raw {
        std::fs::write(dir.join(format!("{name}.raw")), raw).unwrap();
    }
}

/// A tiny xorshift generator, so the tests need no dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn a_new_image_reads_as_zeros_and_checks_clean() {
    let target = fresh(1 << 20, 12, 3, 4);
    let image = open_rw(&target);
    let mut buf = vec![1u8; 1 << 20];
    image.read_at(0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
    let report = image.check().unwrap();
    assert!(report.is_clean(), "{report:?}");
}

#[test]
fn random_writes_read_back_and_leave_the_image_clean() {
    for (bits, version, order) in [(9, 3, 4), (12, 3, 0), (12, 2, 4), (16, 3, 6), (10, 3, 3)] {
        let size: u64 = 3 << 20;
        let target = fresh(size, bits, version, order);
        let image = open_rw(&target);
        let mut model = vec![0u8; size as usize];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ u64::from(bits));
        for round in 0..300u64 {
            let len = 1 + rng.below(3 * (1 << bits)) as usize;
            let at = rng.below(size - len as u64);
            let byte = (round % 250 + 1) as u8;
            let data: Vec<u8> = (0..len).map(|i| byte.wrapping_add(i as u8)).collect();
            image.write_at(at, &data).unwrap();
            model[at as usize..at as usize + len].copy_from_slice(&data);
        }
        let mut back = vec![0u8; size as usize];
        image.read_at(0, &mut back).unwrap();
        assert!(
            back == model,
            "read back differs (bits {bits}, v{version}, order {order})"
        );
        let report = image.check().unwrap();
        assert!(report.is_clean(), "bits {bits} v{version}: {report:?}");
        dump(
            &format!("rand_b{bits}_v{version}_o{order}"),
            &target,
            Some(&model),
        );
        // A new open of the same bytes sees the same disk.
        let again = open_rw(&target);
        let mut back = vec![0u8; size as usize];
        again.read_at(0, &mut back).unwrap();
        assert!(back == model);
    }
}

// ---------------------------------------------------------------------------
// Images made by qemu-img (tests/fixtures, with the hash of the disk each one
// presents, measured with `qemu-img convert -O raw`).

use std::path::{Path, PathBuf};

use atlas_fs_core::error::Error;
use atlas_fs_core::io::block::MemSource;
use sha2::{Digest, Sha256};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn sums() -> Vec<(String, String)> {
    let text = std::fs::read_to_string(fixtures().join("sums.txt")).unwrap();
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

fn read_all(disk: &dyn BlockSource) -> Vec<u8> {
    let mut out = vec![0u8; disk.len() as usize];
    disk.read_at(0, &mut out).unwrap();
    out
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for b in bytes {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

#[test]
fn every_fixture_reads_as_qemu_reads_it() {
    for (name, sum) in sums() {
        let disk = crate::open(&fixtures().join(&name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let bytes = read_all(&*disk);
        assert_eq!(hex(&Sha256::digest(&bytes)), sum, "{name}");
    }
}

#[test]
fn reads_in_odd_pieces_match_a_whole_read() {
    let mut rng = Rng(7);
    for name in [
        "comp_zlib512.qcow2",
        "ext2.qcow2",
        "snap.qcow2",
        "over.qcow2",
        "v0.10_c512.qcow2",
    ] {
        let disk = crate::open(&fixtures().join(name)).unwrap();
        let whole = read_all(&*disk);
        for _ in 0..200 {
            let len = 1 + rng.below(9000) as usize;
            let at = rng.below(whole.len() as u64 - len as u64);
            let mut piece = vec![0u8; len];
            disk.read_at(at, &mut piece).unwrap();
            assert_eq!(
                piece,
                whole[at as usize..at as usize + len],
                "{name} at {at}"
            );
        }
        let mut one = [0u8; 1];
        assert!(disk.read_at(disk.len(), &mut one).is_err());
    }
}

#[test]
fn snapshots_are_listed() {
    let image = Qcow2::new(
        Arc::new(
            atlas_fs_core::io::file::FileSource::open(&fixtures().join("snap.qcow2")).unwrap(),
        ),
        None,
    )
    .unwrap();
    let list = image.snapshots().unwrap();
    let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["s1", "s2"]);
}

#[test]
fn the_header_of_a_compressed_zstd_image_is_understood() {
    let image = crate::open(&fixtures().join("comp_zstd.qcow2")).unwrap();
    assert_eq!(image.len(), 1 << 20);
}

/// Opens a copy of fixture `name` in memory for writing, with its backing
/// disk (read only) when it has one.
fn copy_of(name: &str) -> (Arc<MemTarget>, Option<Arc<dyn BlockSource>>) {
    let bytes = std::fs::read(fixtures().join(name)).unwrap();
    let target = Arc::new(MemTarget::new(bytes));
    let backing: Option<Arc<dyn BlockSource>> = match name {
        "over.qcow2" => Some(crate::open(&fixtures().join("v1.1_c65536.qcow2")).unwrap()),
        "overraw.qcow2" => Some(Arc::new(MemSource::new(
            std::fs::read(fixtures().join("base.raw")).unwrap(),
        ))),
        _ => None,
    };
    (target, backing)
}

#[test]
fn writes_into_every_fixture_read_back_and_check_clean() {
    let dump_dir = std::env::var("QCOW2_DUMP_DIR").ok();
    if let Some(dir) = &dump_dir {
        std::fs::create_dir_all(dir).unwrap();
        for base in ["v1.1_c65536.qcow2", "base.raw"] {
            std::fs::copy(fixtures().join(base), Path::new(dir).join(base)).unwrap();
        }
    }
    for (name, _) in sums() {
        let (target, backing) = copy_of(&name);
        let as_target: Arc<dyn BlockTarget> = target.clone();
        let image = match Qcow2::new_writable(as_target, backing) {
            Ok(image) => image,
            Err(Error::ReadOnly { .. }) if name == "ext2.qcow2" => continue,
            Err(e) => panic!("{name}: {e}"),
        };
        let before = image.check().unwrap();
        assert_eq!(before.corruption_count, 0, "{name} before: {before:?}");
        let mut model = read_all(&image);
        let size = model.len() as u64;
        let mut rng = Rng(0x1234_5678 ^ name.len() as u64);
        for round in 0..150u64 {
            let len = 1 + rng.below(70_000) as usize;
            let at = rng.below(size - len as u64);
            let byte = (round % 200 + 3) as u8;
            let data: Vec<u8> = (0..len).map(|i| byte.wrapping_add((i / 7) as u8)).collect();
            image.write_at(at, &data).unwrap();
            model[at as usize..at as usize + len].copy_from_slice(&data);
        }
        assert!(read_all(&image) == model, "{name}: read back differs");
        let after = image.check().unwrap();
        assert_eq!(after.corruption_count, 0, "{name} after: {after:?}");
        assert!(
            after.leaked_clusters <= before.leaked_clusters,
            "{name}: a clean write leaked: {after:?}"
        );
        if let Some(dir) = &dump_dir {
            let tag = name.trim_end_matches(".qcow2");
            std::fs::write(
                Path::new(dir).join(format!("fx_{tag}.qcow2")),
                target.snapshot(),
            )
            .unwrap();
            std::fs::write(Path::new(dir).join(format!("fx_{tag}.raw")), &model).unwrap();
        }
    }
}

#[test]
fn a_snapshot_keeps_its_clusters_when_the_image_is_written() {
    let (target, _) = copy_of("snap.qcow2");
    let as_target: Arc<dyn BlockTarget> = target.clone();
    let image = Qcow2::new_writable(as_target, None).unwrap();
    image.write_at(0, &[0xee; 3000]).unwrap();
    // The snapshot's own L1 table still reaches the old data: the check
    // counts it, so a cluster freed too early would show as corruption.
    let report = image.check().unwrap();
    assert_eq!(report.corruption_count, 0, "{report:?}");
}

#[test]
fn an_extended_l2_image_is_refused_for_writing() {
    let (target, _) = copy_of("ext2.qcow2");
    let as_target: Arc<dyn BlockTarget> = target;
    assert!(matches!(
        Qcow2::new_writable(as_target, None),
        Err(Error::ReadOnly { .. })
    ));
}
