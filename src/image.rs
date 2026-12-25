// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

// Values that come from the disk go through `num::{add, sub, mul}`. What is
// left in this file is division and remainder by the cluster size (a power of
// two the header check allows, never zero) and counters bounded by the length
// of a buffer.
#![allow(clippy::arithmetic_side_effects)]

//! An opened image: tables, mapping of guest clusters and reading.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::io::block::{BlockSource, BlockTarget, check_range};
use atlas_fs_core::io::file::{FileSource, FileTarget};

use crate::header::{self, Compression, Geometry, Header, MAGIC};
use crate::num::{add, bad, bad_at, be64, mul, sub, to_usize};

/// Bits 9 to 55 of an L1 or L2 entry hold an offset.
pub(crate) const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
/// Bit 63: the cluster is referenced once.
pub(crate) const COPIED: u64 = 1 << 63;
/// Bit 62 of an L2 entry: the cluster is compressed.
pub(crate) const COMPRESSED: u64 = 1 << 62;
/// Bit 0 of an L2 entry: the cluster reads as zeros.
pub(crate) const ZERO: u64 = 1;
/// Deepest chain of backing files.
const MAX_BACKING_DEPTH: u32 = 16;
/// Memory the L2 cache may take.
const L2_CACHE_BYTES: u64 = 32 << 20;

/// What an L2 entry says about one guest cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Map {
    /// Not in this image: the backing file's data, or zeros.
    Unallocated,
    /// Zeros. The host offset is kept when the cluster still has one (or 0).
    Zero(u64),
    /// Data in the cluster at this host offset.
    Data(u64),
    /// Compressed: where the bytes start and how many.
    Compressed { host: u64, len: u64 },
    /// Extended L2: per subcluster allocated (low 32 bits) and zero (high
    /// 32 bits) flags, over the cluster at `host` (0 when none).
    Sub { host: u64, bits: u64 },
}

/// The tables of an open image.
pub(crate) struct State {
    pub l1: Vec<u64>,
    /// L2 tables by host offset.
    pub l2: HashMap<u64, Arc<Vec<u8>>>,
    /// The refcount table's entries.
    pub rc_table: Vec<u64>,
    pub rc_table_offset: u64,
    pub rc_table_clusters: u32,
    /// Refcount blocks by host offset.
    pub rc_blocks: HashMap<u64, Vec<u8>>,
    /// No cluster below this index is free.
    pub hint: u64,
}

/// A qcow2 image: a disk that can be read and, when opened for writing,
/// written.
pub struct Qcow2 {
    pub(crate) file: Arc<dyn BlockSource>,
    pub(crate) target: Option<Arc<dyn BlockTarget>>,
    pub(crate) header: Header,
    pub(crate) geo: Geometry,
    pub(crate) backing: Option<Arc<dyn BlockSource>>,
    pub(crate) state: Mutex<State>,
    /// The cluster index and bytes of the last compressed cluster read.
    decompressed: Mutex<Option<(u64, Arc<Vec<u8>>)>>,
}

impl std::fmt::Debug for Qcow2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qcow2")
            .field("size", &self.header.size)
            .field("version", &self.header.version)
            .field("writable", &self.target.is_some())
            .finish_non_exhaustive()
    }
}

impl Qcow2 {
    /// Opens the image in `file` for reading. `backing` is the disk under it,
    /// when the header names one; reads of clusters the image does not hold
    /// go there.
    pub fn new(file: Arc<dyn BlockSource>, backing: Option<Arc<dyn BlockSource>>) -> Result<Self> {
        Self::build(file, None, backing)
    }

    /// Opens the image in `target` for reading and writing. Nothing is
    /// written until the first [`BlockTarget::write_at`], except that a dirty
    /// image that passes [`Qcow2::check`] has its dirty mark cleared. Fails
    /// with [`Error::ReadOnly`] when this crate does not write the image.
    pub fn new_writable(
        target: Arc<dyn BlockTarget>,
        backing: Option<Arc<dyn BlockSource>>,
    ) -> Result<Self> {
        let file: Arc<dyn BlockSource> = Arc::new(Upcast(target.clone()));
        Self::build(file, Some(target), backing)
    }

    /// Whether the image in `file` can be written by this crate, or the
    /// reason it cannot. Reads the header only, so a dirty image whose
    /// reference counts are behind its tables is refused later, at opening.
    /// Writes nothing.
    pub fn check_writable(file: &dyn BlockSource) -> Result<()> {
        let header = header::parse(file)?;
        refuse_writing(&header)
    }

    fn build(
        file: Arc<dyn BlockSource>,
        target: Option<Arc<dyn BlockTarget>>,
        backing: Option<Arc<dyn BlockSource>>,
    ) -> Result<Self> {
        let header = header::parse(&*file)?;
        if target.is_some() {
            refuse_writing(&header)?;
        }
        let geo = Geometry::new(&header)?;
        let file_len = file.len();
        let l1 = read_u64s(&*file, header.l1_offset, u64::from(header.l1_size))?;
        let rc_entries = mul(u64::from(header.refcount_table_clusters), geo.cluster_size)? / 8;
        let rc_table = read_u64s(&*file, header.refcount_table_offset, rc_entries)?;
        let state = State {
            l1,
            l2: HashMap::new(),
            rc_table,
            rc_table_offset: header.refcount_table_offset,
            rc_table_clusters: header.refcount_table_clusters,
            rc_blocks: HashMap::new(),
            hint: 0,
        };
        let image = Self {
            file,
            target,
            header,
            geo,
            backing,
            state: Mutex::new(state),
            decompressed: Mutex::new(None),
        };
        if image.target.is_some() && image.header.dirty() {
            // A writer that was cut left the dirty bit. Its refcounts may be
            // behind its tables; writing on top of that would corrupt.
            let report = image.check()?;
            if !report.corruptions.is_empty() {
                return Err(Error::ReadOnly {
                    reason: "this image was not closed cleanly and its reference counts are behind its tables; repair it with qemu-img check -r all first".into(),
                });
            }
            image.clear_dirty()?;
        }
        let _ = file_len;
        Ok(image)
    }

    /// What the header says.
    #[must_use]
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The name of the backing file, as the header stores it.
    #[must_use]
    pub fn backing_file(&self) -> Option<&str> {
        self.header.backing_file.as_deref()
    }

    pub(crate) fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| bad("the image's tables were left in a bad state by a panic"))
    }

    pub(crate) fn writer(&self) -> Result<&Arc<dyn BlockTarget>> {
        self.target.as_ref().ok_or_else(|| Error::ReadOnly {
            reason: "this image is open for reading".into(),
        })
    }

    /// The L2 table at host offset `offset`.
    pub(crate) fn l2_table(&self, st: &mut State, offset: u64) -> Result<Arc<Vec<u8>>> {
        if let Some(found) = st.l2.get(&offset) {
            return Ok(found.clone());
        }
        let size = self.geo.cluster_size;
        if !offset.is_multiple_of(size) || offset < size || add(offset, size)? > self.file.len() {
            return Err(bad_at(offset, "an L2 table lies outside the file"));
        }
        let mut bytes = vec![0u8; to_usize(size)?];
        self.file.read_at(offset, &mut bytes)?;
        let table = Arc::new(bytes);
        if mul(st.l2.len() as u64, size)? >= L2_CACHE_BYTES {
            st.l2.clear();
        }
        st.l2.insert(offset, table.clone());
        Ok(table)
    }

    /// What the L1 entry for cluster `cluster` says: the L2 table's offset, or
    /// 0 for none.
    pub(crate) fn l2_offset(&self, st: &State, cluster: u64) -> Result<u64> {
        let slot = to_usize(cluster / self.geo.l2_entries)?;
        let entry = *st
            .l1
            .get(slot)
            .ok_or_else(|| bad("a cluster beyond the L1 table"))?;
        let reserved = entry & !(OFFSET_MASK | COPIED);
        if reserved != 0 {
            return Err(bad("an L1 entry has reserved bits set"));
        }
        let offset = entry & OFFSET_MASK;
        if offset != 0 && !offset.is_multiple_of(self.geo.cluster_size) {
            return Err(bad_at(offset, "an L2 table is not cluster aligned"));
        }
        Ok(offset)
    }

    /// What guest cluster `cluster` maps to.
    pub(crate) fn resolve(&self, st: &mut State, cluster: u64) -> Result<Map> {
        let l2 = self.l2_offset(st, cluster)?;
        if l2 == 0 {
            return Ok(Map::Unallocated);
        }
        let table = self.l2_table(st, l2)?;
        let index = cluster % self.geo.l2_entries;
        let entry_bytes: u64 = if self.geo.extended { 16 } else { 8 };
        let at = to_usize(mul(index, entry_bytes)?)?;
        let word = be64(&table, at)?;
        let bitmap = if self.geo.extended {
            be64(&table, at + 8)?
        } else {
            0
        };
        self.decode(word, bitmap)
    }

    /// Reads an L2 entry (and, with extended L2, its bitmap).
    pub(crate) fn decode(&self, word: u64, bitmap: u64) -> Result<Map> {
        if word & COMPRESSED != 0 {
            let shift = 62 - (self.geo.cluster_bits - 8);
            let host = word & ((1u64 << shift) - 1);
            let extra = (word >> shift) & ((1u64 << (self.geo.cluster_bits - 8)) - 1);
            let sectors = add(extra, 1)?;
            let len = sub(mul(sectors, 512)?, host & 511)?;
            if host == 0 {
                return Err(bad("a compressed cluster at offset 0"));
            }
            return Ok(Map::Compressed { host, len });
        }
        let host = word & OFFSET_MASK;
        let reserved = word & !(OFFSET_MASK | COPIED | ZERO);
        if reserved != 0 {
            return Err(bad("an L2 entry has reserved bits set"));
        }
        if !host.is_multiple_of(self.geo.cluster_size) {
            return Err(bad_at(host, "a data cluster is not cluster aligned"));
        }
        if self.geo.extended {
            if bitmap == 0 && host == 0 {
                return Ok(Map::Unallocated);
            }
            return Ok(Map::Sub { host, bits: bitmap });
        }
        if word & ZERO != 0 {
            if self.header.version < 3 {
                return Err(bad("a zero flag in a version 2 image"));
            }
            return Ok(Map::Zero(host));
        }
        if host == 0 {
            return Ok(Map::Unallocated);
        }
        Ok(Map::Data(host))
    }

    /// Reads data of the image file at `at`. What lies past the end of the
    /// file reads as zeros, as qemu reads a last cluster it never filled.
    pub(crate) fn read_host(&self, at: u64, out: &mut [u8]) -> Result<()> {
        let available = self.file.len().saturating_sub(at);
        let take = to_usize(available.min(out.len() as u64))?;
        let (head, tail) = out.split_at_mut(take);
        if !head.is_empty() {
            self.file.read_at(at, head)?;
        }
        tail.fill(0);
        Ok(())
    }

    /// Fills `out` from the backing file (or zeros) at guest offset `at`.
    fn read_backing(&self, at: u64, out: &mut [u8]) -> Result<()> {
        let Some(backing) = &self.backing else {
            out.fill(0);
            return Ok(());
        };
        let available = backing.len().saturating_sub(at);
        let take = to_usize(available.min(out.len() as u64))?;
        let (head, tail) = out.split_at_mut(take);
        if !head.is_empty() {
            backing.read_at(at, head)?;
        }
        tail.fill(0);
        Ok(())
    }

    /// The bytes of the compressed cluster `cluster`.
    pub(crate) fn decompress(&self, cluster: u64, host: u64, len: u64) -> Result<Arc<Vec<u8>>> {
        if let Ok(guard) = self.decompressed.lock()
            && let Some((index, bytes)) = guard.as_ref()
            && *index == cluster
            && self.target.is_none()
        {
            return Ok(bytes.clone());
        }
        let file_len = self.file.len();
        if host >= file_len {
            return Err(bad_at(host, "a compressed cluster lies outside the file"));
        }
        let take = len.min(sub(file_len, host)?);
        let mut raw = vec![0u8; to_usize(take)?];
        self.file.read_at(host, &mut raw)?;
        let size = to_usize(self.geo.cluster_size)?;
        let mut out = match self.header.compression {
            Compression::Zlib => miniz_oxide::inflate::decompress_to_vec_with_limit(&raw, size)
                .map_err(|_| bad_at(host, "a compressed cluster does not inflate"))?,
            Compression::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new(&raw[..])
                    .map_err(|_| bad_at(host, "a compressed cluster is not a zstd frame"))?
                    .single_frame();
                let mut out = Vec::with_capacity(size);
                (&mut decoder)
                    .take(size as u64 + 1)
                    .read_to_end(&mut out)
                    .map_err(|_| bad_at(host, "a compressed cluster does not decode"))?;
                out
            }
        };
        if out.len() > size {
            return Err(bad_at(
                host,
                "a compressed cluster is longer than a cluster",
            ));
        }
        out.resize(size, 0);
        let bytes = Arc::new(out);
        if let Ok(mut guard) = self.decompressed.lock() {
            *guard = Some((cluster, bytes.clone()));
        }
        Ok(bytes)
    }

    /// Reads the part of cluster `cluster` from `within` into `out`.
    pub(crate) fn read_part(
        &self,
        map: Map,
        cluster: u64,
        within: u64,
        out: &mut [u8],
    ) -> Result<()> {
        let guest = add(mul(cluster, self.geo.cluster_size)?, within)?;
        match map {
            Map::Unallocated => self.read_backing(guest, out),
            Map::Zero(_) => {
                out.fill(0);
                Ok(())
            }
            Map::Data(host) => self.read_host(add(host, within)?, out),
            Map::Compressed { host, len } => {
                let bytes = self.decompress(cluster, host, len)?;
                let from = to_usize(within)?;
                let part = bytes
                    .get(from..add(from as u64, out.len() as u64).and_then(to_usize)?)
                    .ok_or_else(|| bad("a read past a decompressed cluster"))?;
                out.copy_from_slice(part);
                Ok(())
            }
            Map::Sub { host, bits } => self.read_subclusters(host, bits, guest, within, out),
        }
    }

    /// Extended L2: each subcluster is zeros, data or not here.
    fn read_subclusters(
        &self,
        host: u64,
        bits: u64,
        guest: u64,
        within: u64,
        out: &mut [u8],
    ) -> Result<()> {
        let sub_size = self.geo.sub_size;
        let mut done = 0usize;
        while done < out.len() {
            let pos = add(within, done as u64)?;
            let which = pos / sub_size;
            let inside = pos % sub_size;
            let take = to_usize((sub_size - inside).min((out.len() - done) as u64))?;
            let part = out
                .get_mut(done..done + take)
                .ok_or_else(|| bad("a read past its buffer"))?;
            let flag = 1u64 << which;
            if bits >> 32 & flag != 0 {
                part.fill(0);
            } else if bits & flag != 0 {
                self.read_host(add(host, pos)?, part)?;
            } else {
                self.read_backing(add(guest, done as u64)?, part)?;
            }
            done += take;
        }
        Ok(())
    }

    /// The reads of [`BlockSource::read_at`], with the tables already locked.
    pub(crate) fn read_locked(&self, st: &mut State, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = add(offset, done as u64)?;
            let cluster = pos / self.geo.cluster_size;
            let within = pos % self.geo.cluster_size;
            let take = to_usize((self.geo.cluster_size - within).min((buf.len() - done) as u64))?;
            let map = self.resolve(st, cluster)?;
            let part = buf
                .get_mut(done..done + take)
                .ok_or_else(|| bad("a read past its buffer"))?;
            self.read_part(map, cluster, within, part)?;
            done += take;
        }
        Ok(())
    }

    /// Reads the size of every refcount-table slot and the table's own
    /// clusters; used by the checker.
    pub(crate) fn rc_table_clusters(&self, st: &State) -> u32 {
        st.rc_table_clusters
    }
}

impl BlockSource for Qcow2 {
    fn len(&self) -> u64 {
        self.header.size
    }

    fn sector_size(&self) -> u32 {
        512
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.header.size)?;
        if self.target.is_some() {
            let mut st = self.lock()?;
            return self.read_locked(&mut st, offset, buf);
        }
        // Read-only: the tables are locked for one cluster at a time and the
        // data is read without the lock, so threads read side by side.
        let mut done = 0usize;
        while done < buf.len() {
            let pos = add(offset, done as u64)?;
            let cluster = pos / self.geo.cluster_size;
            let within = pos % self.geo.cluster_size;
            let take = to_usize((self.geo.cluster_size - within).min((buf.len() - done) as u64))?;
            let map = {
                let mut st = self.lock()?;
                self.resolve(&mut st, cluster)?
            };
            let part = buf
                .get_mut(done..done + take)
                .ok_or_else(|| bad("a read past its buffer"))?;
            self.read_part(map, cluster, within, part)?;
            done += take;
        }
        Ok(())
    }
}

/// A `BlockTarget` seen as the `BlockSource` it extends.
struct Upcast(Arc<dyn BlockTarget>);

impl BlockSource for Upcast {
    fn len(&self) -> u64 {
        self.0.len()
    }

    fn sector_size(&self) -> u32 {
        self.0.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read_at(offset, buf)
    }
}

/// The reasons this crate does not write an image, as [`Error::ReadOnly`].
fn refuse_writing(header: &Header) -> Result<()> {
    let why = if header.incompatible & header::INCOMPAT_CORRUPT != 0 {
        "the image is marked corrupt"
    } else if header.has_bitmaps {
        "images with persistent dirty bitmaps are read-only"
    } else {
        return Ok(());
    };
    Err(Error::ReadOnly { reason: why.into() })
}

/// `count` big-endian `u64`s at `offset`.
fn read_u64s(file: &dyn BlockSource, offset: u64, count: u64) -> Result<Vec<u64>> {
    let bytes = mul(count, 8)?;
    if add(offset, bytes)? > file.len() {
        return Err(bad_at(offset, "a table lies outside the file"));
    }
    let mut raw = vec![0u8; to_usize(bytes)?];
    file.read_at(offset, &mut raw)?;
    let (words, _) = raw.as_chunks::<8>();
    Ok(words.iter().map(|w| u64::from_be_bytes(*w)).collect())
}

/// Opens the backing chain of the image at `path`.
fn open_backing(path: &Path, header: &Header, depth: u32) -> Result<Option<Arc<dyn BlockSource>>> {
    let Some(name) = &header.backing_file else {
        return Ok(None);
    };
    if depth >= MAX_BACKING_DEPTH {
        return Err(Error::unsupported("a chain of backing files that deep"));
    }
    if name.starts_with("json:") || name.contains("://") {
        return Err(Error::unsupported(format!(
            "the backing file {name:?} is not a plain file"
        )));
    }
    let named = Path::new(name);
    let full: PathBuf = if named.is_absolute() {
        named.to_path_buf()
    } else {
        path.parent().unwrap_or_else(|| Path::new("")).join(named)
    };
    // Asked before the path is looked at: looking already reaches a server.
    if !crate::link::may_follow(path, &full) {
        return Err(Error::unsupported(format!(
            "the backing file {name:?} is on another computer or is a device"
        )));
    }
    if std::fs::metadata(&full).is_ok_and(|meta| !meta.is_file()) {
        return Err(Error::unsupported(format!(
            "the backing file {name:?} is not a plain file"
        )));
    }
    let missing = |error: Error| {
        Error::unsupported(format!(
            "the backing file {} cannot be opened: {error}",
            full.display()
        ))
    };
    let file: Arc<dyn BlockSource> = Arc::new(FileSource::open(&full).map_err(missing)?);
    let format = header.backing_format.as_deref();
    let is_qcow2 = match format {
        Some("qcow2") => true,
        Some("raw") => false,
        Some(other) => {
            return Err(Error::unsupported(format!(
                "a backing file in the {other} format"
            )));
        }
        None => {
            let mut head = [0u8; 4];
            file.len() >= 4 && file.read_at(0, &mut head).is_ok() && head == MAGIC
        }
    };
    if !is_qcow2 {
        return Ok(Some(file));
    }
    let inner_header = header::parse(&*file)?;
    let below = open_backing(&full, &inner_header, depth + 1)?;
    Ok(Some(Arc::new(Qcow2::new(file, below)?)))
}

/// Opens the qcow2 image at `path` for reading, with its backing files.
pub fn open(path: &Path) -> Result<Arc<dyn BlockSource>> {
    let file: Arc<dyn BlockSource> = Arc::new(FileSource::open(path)?);
    let header = header::parse(&*file)?;
    let backing = open_backing(path, &header, 0)?;
    Ok(Arc::new(Qcow2::new(file, backing)?))
}

/// Opens the qcow2 image at `path` for reading and writing, with its backing
/// files (read only).
pub fn open_for_writing(path: &Path) -> Result<Qcow2> {
    let readable = FileSource::open(path)?;
    let header = header::parse(&readable)?;
    refuse_writing(&header)?;
    let backing = open_backing(path, &header, 0)?;
    let target: Arc<dyn BlockTarget> = Arc::new(FileTarget::open(path)?);
    Qcow2::new_writable(target, backing)
}
