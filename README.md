# atlas-qcow2

Read and write QEMU qcow2 disk images (versions 2 and 3) in pure Rust, with no `unsafe` and no QEMU. Part of the [Disk Atlas](https://disk-atlas.julianloy.com/docs) family: an opened image is a `BlockSource` of `atlas-fs-core` (and a `BlockTarget` when opened for writing), so any filesystem reader or writer of the family works on top of it.

## Quick start

```rust,no_run
use std::path::Path;
use atlas_fs_core::io::block::BlockSource;

let disk = atlas_qcow2::open(Path::new("disk.qcow2"))?;
println!("{} bytes of disk", disk.len());
# Ok::<(), atlas_fs_core::error::Error>(())
```

## What it does

| Area | Supported |
|---|---|
| Versions | 2 and 3; cluster sizes 512 B to 2 MiB; refcount widths 1 to 64 bits |
| Reading | L1/L2 tables, zero clusters, compressed clusters (zlib as raw deflate, zstd), extended L2 with subclusters, backing files read through the chain (relative or absolute names, `raw` or `qcow2`; a name that leads to a device or to a network share other than the image's own, automounted `/net` folders included, is refused), internal snapshots listed |
| Writing | allocate on write (with extended L2 a write replaces the whole cluster and marks every subcluster allocated); a cluster shared with a snapshot, a compressed cluster and a cluster only the backing file has are copied before they change (a zero cluster is filled, in its own cluster when it has one); the refcount table and its blocks grow as the file does |
| Crash safety | a cluster is counted before it is used, its data is durable before the table entry that reaches it, and a cluster is released only after the entry that stopped reaching it is durable: a cut leaves leaked space, never an under-counted cluster (`qemu-img check` exit 3 at worst) |
| Check | `Qcow2::check` counts every reference again from the header, the tables and every snapshot, and compares with the stored refcounts |
| Create | `create` makes an empty image (version 2 or 3, any cluster size, an optional backing file name) |
| Refused | encrypted images, external data files (an error to open); images with persistent bitmaps, images marked corrupt, and dirty images whose refcounts are behind their tables (read-only: `Error::ReadOnly` with the reason) |

Every length, offset and count read from the file is validated before use; the parsers return errors and never panic.

## Install

```toml
[dependencies]
atlas-qcow2 = "26.2.0-a"
```

Versions follow `26.MAJOR.MINOR-STAGE`: the year, the major and minor version, and a stage letter (`a` alpha, `b` beta, `s` stable). Cargo treats a stage suffix as a pre-release, so name the version exactly as above.

## Licence

Licensed under either of Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or MIT license
([LICENSE-MIT](LICENSE-MIT)) at your option.
## Capabilities

<!-- capabilities:qcow2 -->
**QEMU qcow2** (image)

| Feature | Read | Write |
|---|---|---|
| Browse | generated images (`release:qcow2`) | - |
| Dynamic image | generated images (`release:qcow2`) | - |
| Overwrite | - | generated images (`release:qcow2`): qemu-img check: no corruption |
| Crash safety | - | partial (`release:qcow2`): qemu-img check reports leaks only after cuts (exit 3), as qemu's own writers do |
<!-- /capabilities:qcow2 -->
