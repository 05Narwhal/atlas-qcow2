// SPDX-License-Identifier: MIT OR Apache-2.0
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
        "overraw.qcow2" | "v2raw.qcow2" => Some(Arc::new(MemSource::new(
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
fn an_extended_l2_image_is_written_whole_clusters_at_a_time() {
    let (target, _) = copy_of("ext2.qcow2");
    let as_target: Arc<dyn BlockTarget> = target.clone();
    let image = Qcow2::new_writable(as_target, None).unwrap();
    let mut model = read_all(&image);
    // Inside one subcluster, across subclusters, over a zeroed run, and over
    // the cluster that was never written.
    for (at, len, byte) in [
        (2500usize, 700usize, 0x41u8),
        (100_000, 5000, 0x42),
        (1_500_000, 3, 0x43),
        (0, 70_000, 0x44),
    ] {
        image.write_at(at as u64, &vec![byte; len]).unwrap();
        model[at..at + len].fill(byte);
        assert!(read_all(&image) == model, "after the write at {at}");
        let report = image.check().unwrap();
        assert_eq!(report.corruption_count, 0, "{report:?}");
    }
}

// ---------------------------------------------------------------------------
// Hostile bytes: every one of these is an error, none a panic.

fn patched(name: &str, edits: &[(usize, &[u8])]) -> Vec<u8> {
    let mut bytes = std::fs::read(fixtures().join(name)).unwrap();
    for (at, with) in edits {
        bytes[*at..*at + with.len()].copy_from_slice(with);
    }
    bytes
}

fn opens(bytes: Vec<u8>) -> atlas_fs_core::error::Result<Qcow2> {
    Qcow2::new(Arc::new(MemSource::new(bytes)), None)
}

#[test]
fn a_damaged_header_is_an_error() {
    let name = "v1.1_c65536.qcow2";
    assert!(opens(vec![0u8; 10]).is_err());
    assert!(opens(patched(name, &[(0, b"QFI\xfc")])).is_err());
    assert!(opens(patched(name, &[(4, &9u32.to_be_bytes())])).is_err());
    assert!(opens(patched(name, &[(20, &8u32.to_be_bytes())])).is_err());
    assert!(opens(patched(name, &[(20, &22u32.to_be_bytes())])).is_err());
    // Encrypted.
    let e = opens(patched(name, &[(32, &1u32.to_be_bytes())])).unwrap_err();
    assert!(matches!(e, Error::Unsupported(_)));
    // An L1 table that cannot hold the disk, or lies outside the file.
    assert!(opens(patched(name, &[(36, &0u32.to_be_bytes())])).is_err());
    assert!(opens(patched(name, &[(40, &(1u64 << 40).to_be_bytes())])).is_err());
    assert!(opens(patched(name, &[(48, &(1u64 << 40).to_be_bytes())])).is_err());
    // An absurd size.
    assert!(opens(patched(name, &[(24, &u64::MAX.to_be_bytes())])).is_err());
    // An incompatible feature this crate does not know.
    let e = opens(patched(name, &[(72, &(1u64 << 40).to_be_bytes())])).unwrap_err();
    assert!(matches!(e, Error::Unsupported(_)));
    // A refcount width that does not exist.
    assert!(opens(patched(name, &[(96, &9u32.to_be_bytes())])).is_err());
}

#[test]
fn damaged_tables_fail_the_read_and_the_check_not_the_process() {
    let name = "v1.1_c65536.qcow2";
    let good = std::fs::read(fixtures().join(name)).unwrap();
    let l1_at = u64::from_be_bytes(good[40..48].try_into().unwrap()) as usize;
    // The first L1 entry points far outside the file.
    let image = opens(patched(
        name,
        &[(l1_at, &(0x8000_0000_0000_0000u64 | (1 << 40)).to_be_bytes())],
    ))
    .unwrap();
    let mut buf = [0u8; 16];
    assert!(image.read_at(0, &mut buf).is_err());
    assert!(image.check().unwrap().corruption_count > 0);
    // Reserved bits in an L1 entry.
    let image = opens(patched(
        name,
        &[(l1_at, &0x0000_0000_0000_0010u64.to_be_bytes())],
    ))
    .unwrap();
    assert!(image.read_at(0, &mut buf).is_err());
    // Every L1 entry on one table: a loop of references the check must end.
    let first = u64::from_be_bytes(good[l1_at..l1_at + 8].try_into().unwrap());
    let l1_len = u32::from_be_bytes(good[36..40].try_into().unwrap()) as usize;
    let mut edits = Vec::new();
    for k in 0..l1_len {
        edits.push((l1_at + 8 * k, first.to_be_bytes()));
    }
    let refs: Vec<(usize, &[u8])> = edits.iter().map(|(a, b)| (*a, &b[..])).collect();
    let image = opens(patched(name, &refs)).unwrap();
    let _ = image.check();
}

#[test]
fn a_compressed_cluster_that_is_garbage_is_an_error() {
    let name = "comp_zlib.qcow2";
    let good = std::fs::read(fixtures().join(name)).unwrap();
    let image = opens(good.clone()).unwrap();
    // Find the compressed entry of the first L2 table and break its bytes.
    let l1_at = u64::from_be_bytes(good[40..48].try_into().unwrap()) as usize;
    let l2 = (u64::from_be_bytes(good[l1_at..l1_at + 8].try_into().unwrap())
        & 0x00ff_ffff_ffff_fe00) as usize;
    let mut broken = good.clone();
    let mut hit = false;
    for k in 0..(1usize << 16) / 8 {
        let word = u64::from_be_bytes(good[l2 + 8 * k..l2 + 8 * k + 8].try_into().unwrap());
        if word >> 62 & 1 == 1 {
            let x = 62 - (16 - 8);
            let host = (word & ((1u64 << x) - 1)) as usize;
            for b in &mut broken[host..host + 64] {
                *b = 0xff;
            }
            hit = true;
            let broken = opens(broken.clone()).unwrap();
            let mut cluster = vec![0u8; 1 << 16];
            assert!(broken.read_at((k as u64) << 16, &mut cluster).is_err());
            break;
        }
    }
    assert!(hit);
    drop(image);
}

#[test]
fn a_dirty_image_with_counts_behind_its_tables_is_not_written() {
    let name = "v1.1_c65536.qcow2";
    let good = std::fs::read(fixtures().join(name)).unwrap();
    // Dirty, and the count of cluster 5 (a data cluster) set to 0.
    let rt = u64::from_be_bytes(good[48..56].try_into().unwrap()) as usize;
    let block = u64::from_be_bytes(good[rt..rt + 8].try_into().unwrap()) as usize;
    let mut bad = good.clone();
    bad[72..80].copy_from_slice(&1u64.to_be_bytes());
    bad[block + 10..block + 12].copy_from_slice(&0u16.to_be_bytes());
    let target: Arc<dyn BlockTarget> = Arc::new(MemTarget::new(bad.clone()));
    assert!(matches!(
        Qcow2::new_writable(target, None),
        Err(Error::ReadOnly { .. })
    ));
    // Read only, it still opens.
    assert!(opens(bad).is_ok());
    // Dirty with sound counts: opens for writing and the bit is cleared.
    let mut dirty = good.clone();
    dirty[72..80].copy_from_slice(&1u64.to_be_bytes());
    let mem = Arc::new(MemTarget::new(dirty));
    let as_target: Arc<dyn BlockTarget> = mem.clone();
    Qcow2::new_writable(as_target, None).unwrap();
    assert_eq!(&mem.snapshot()[72..80], &[0u8; 8]);
}

#[test]
fn counts_that_fill_the_whole_address_space_end_the_allocator_with_an_error() {
    // Found by the fuzz target: every count full, so the next free cluster
    // was far past the end of the file and the file was made that long.
    let name = "v1.1_c65536.qcow2";
    let good = std::fs::read(fixtures().join(name)).unwrap();
    let rt = u64::from_be_bytes(good[48..56].try_into().unwrap()) as usize;
    let block = u64::from_be_bytes(good[rt..rt + 8].try_into().unwrap()) as usize;
    let mut bad = good.clone();
    for b in &mut bad[block..block + 65536] {
        *b = 0xff;
    }
    let mem = Arc::new(MemTarget::new(bad));
    let as_target: Arc<dyn BlockTarget> = mem.clone();
    let image = Qcow2::new_writable(as_target, None).unwrap();
    let before = mem.snapshot().len();
    assert!(image.write_at(1 << 20, &[1u8; 100]).is_err());
    assert!(mem.snapshot().len() <= before + (1 << 20));
}

#[test]
fn a_version_2_image_names_its_backing_format_too() {
    // qemu writes the backing format extension at offset 72 in version 2
    // as well. A raw backing disk whose first bytes look like a qcow2 header
    // must stay a raw disk.
    let dir = std::env::temp_dir().join(format!("atlas-qcow2-v2raw-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(fixtures().join("v2raw.qcow2"), dir.join("v2raw.qcow2")).unwrap();
    let mut base = std::fs::read(fixtures().join("base.raw")).unwrap();
    base[..4].copy_from_slice(b"QFI\xfb");
    base[4..8].copy_from_slice(&3u32.to_be_bytes());
    std::fs::write(dir.join("base.raw"), &base).unwrap();
    let disk = crate::open(&dir.join("v2raw.qcow2")).unwrap();
    let mut head = [0u8; 8];
    disk.read_at(0, &mut head).unwrap();
    assert_eq!(&head[..4], b"QFI\xfb");
    let header = crate::Qcow2::new(
        Arc::new(atlas_fs_core::io::file::FileSource::open(&dir.join("v2raw.qcow2")).unwrap()),
        None,
    )
    .unwrap();
    assert_eq!(header.header().backing_format.as_deref(), Some("raw"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_shared_l2_table_is_copied_before_it_changes() {
    // `snaplast.qcow2` was snapshotted as qemu's last act: its L2 tables
    // are still shared with the snapshot, so the first write copies one.
    let (target, _) = copy_of("snaplast.qcow2");
    let as_target: Arc<dyn BlockTarget> = target.clone();
    let image = Qcow2::new_writable(as_target, None).unwrap();
    let before = image.lock().unwrap().l1.clone();
    let shared = before[0] & 0x00ff_ffff_ffff_fe00;
    assert_ne!(shared, 0);
    assert_eq!(
        image
            .rc_get(&mut image.lock().unwrap(), shared / 65536)
            .unwrap(),
        2
    );
    let original = read_all(&image);
    image.write_at(1000, &[0x5c; 5000]).unwrap();
    let after = image.lock().unwrap().l1.clone();
    assert_ne!(
        after[0] & 0x00ff_ffff_ffff_fe00,
        shared,
        "the shared table was written in place"
    );
    assert_eq!(
        image
            .rc_get(&mut image.lock().unwrap(), shared / 65536)
            .unwrap(),
        1
    );
    let report = image.check().unwrap();
    assert_eq!(report.corruption_count, 0, "{report:?}");
    // The snapshot still reaches the old data: its disk is the old one.
    let snapshot_l1 = image.snapshots().unwrap()[0].l1_offset;
    assert_ne!(snapshot_l1, 0);
    let mut now = original.clone();
    now[1000..6000].fill(0x5c);
    assert!(read_all(&image) == now);
}
