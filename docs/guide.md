## Opening an image

[`open`] takes a path and returns the guest disk as a [`BlockSource`](atlas_fs_core::io::block::BlockSource), with any backing files opened too.

```rust,no_run
use std::path::Path;

use atlas_fs_core::io::block::BlockSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let disk = atlas_qcow2::open(Path::new("disk.qcow2"))?;
let mut first_sector = vec![0u8; 512];
disk.read_at(0, &mut first_sector)?;
println!("{} bytes of disk", disk.len());
# Ok(())
# }
```

The disk usually holds a partition table. Read it with the `atlas-partition` crate.

To look at the header, or to open an image that is not a file, use [`Qcow2::new`] with a `BlockSource` and its backing disk. [`Qcow2::header`] gives the version, sizes, feature bits and compression.

### What is read

| Feature | Read |
|---|---|
| Versions 2 and 3, clusters of 512 bytes to 2 MiB | yes |
| Extended L2 tables with subclusters | yes |
| Zero clusters | yes |
| Compressed clusters, zlib (raw deflate) and zstd | yes |
| Backing files | yes |
| Internal snapshots | listed only |
| Encrypted images | refused |
| External data files | refused |

An image with an incompatible feature bit the crate does not know is refused too.

## Backing files and snapshots

A backing file is the disk under an image. Clusters the image does not hold are read from it. [`open`] follows the chain:

- names may be relative to the image's folder, or absolute;
- the format is `raw` or `qcow2`, taken from the header or recognised by its first bytes;
- a chain of more than 16 files is refused;
- a name that leads to a device, to a network share other than the image's own, or into an automounted `/net` folder is refused before it is touched;
- `json:` names and URLs are refused.

[`Qcow2::backing_file`] gives the name as the header stores it.

### Internal snapshots

An image can keep earlier states inside itself. The crate opens the **active** state. [`Qcow2::snapshots`] lists the others (id, name, time, sizes), but it cannot open, create, apply or delete them.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let file = Arc::new(FileSource::open(Path::new("disk.qcow2"))?);
let image = atlas_qcow2::Qcow2::new(file, None)?;
for snapshot in image.snapshots()? {
    println!("{} {}", snapshot.id, snapshot.name);
}
# Ok(())
# }
```

## Writing

[`open_for_writing`] returns a [`Qcow2`] that is also a [`BlockTarget`](atlas_fs_core::io::block::BlockTarget). Backing files stay read only. [`Qcow2::new_writable`] does the same over your own `BlockTarget`, which must be able to grow.

```rust,no_run
use std::path::Path;

use atlas_fs_core::io::block::BlockTarget;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let image = atlas_qcow2::open_for_writing(Path::new("disk.qcow2"))?;
image.write_at(1 << 20, b"changed")?;
image.flush()?;
# Ok(())
# }
```

Writes allocate clusters as needed, and the file grows. A cluster that is shared with a snapshot, compressed, or only in the backing file is copied before it changes, so snapshots and backing files keep their data. The disk size does not change.

### If a write is cut off

A cluster is counted before it is used, its data is flushed before the table entry that points at it, and it is released only after nothing points at it. A power cut can leave *leaked* clusters (lost space), not a table that points at an uncounted cluster. `qemu-img check -r leaks` gives the space back.

Data written into a cluster the image already owns goes there in place, as on a real disk.

### Images that are not written

[`open_for_writing`] fails with `ReadOnly` for an image marked corrupt, an image with persistent dirty bitmaps, and a *dirty* image whose reference counts are behind its tables. A dirty image that passes [`Qcow2::check`] has its dirty mark cleared when it is opened.

[`Qcow2::check_writable`] asks without opening for writing. It looks at the header only, so a dirty image can still be refused at opening.

## Creating and checking

[`create`] writes an empty image into a target that can grow. [`CreateOptions::new`] gives a version 3 image with 64 KiB clusters; the fields change the cluster size, version, refcount width and backing file.

```rust,no_run
use std::path::Path;

use atlas_fs_core::io::file::FileTarget;
use atlas_qcow2::CreateOptions;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
std::fs::File::create("new.qcow2").expect("create the file");
let file = FileTarget::open(Path::new("new.qcow2"))?;
atlas_qcow2::create(&file, &CreateOptions::new(8 << 30))?;
# Ok(())
# }
```

For an overlay, set [`CreateOptions::backing_file`] and [`CreateOptions::backing_format`], and give the size of the disk under it. The format is stored in version 3 images only.

[`Qcow2::check`] counts every reference to every cluster again, from the header, the tables and all snapshots, and compares that with the stored counts. It returns a [`CheckReport`]: corruptions, and leaked clusters. It does not repair.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let file = Arc::new(FileSource::open(Path::new("disk.qcow2"))?);
let report = atlas_qcow2::Qcow2::new(file, None)?.check()?;
println!("clean: {}, leaked: {}", report.is_clean(), report.leaked_clusters);
# Ok(())
# }
```

## Safety and limits

- **No `unsafe`.** The crate forbids it.
- **On-disk bytes are hostile.** Every offset, size and table entry is checked before use. Damage is an error, never a panic.
- **Limits.** 16 million L1 entries, a refcount table of 64 MiB, 65,536 snapshots, 16 backing files. A check gives up on an image with too many references.
- **Testing.** Reading is compared with images made by `qemu-img`. After writing, `qemu-img check` finds no corruption; after interrupted writes it reports leaks only.
- **Fuzzed.** A `cargo-fuzz` target in `fuzz/` runs the parser on arbitrary bytes.

[`CAPABILITIES`] is the same information as data.
