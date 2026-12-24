# squeezefs design

## Intent

A FUSE filesystem in Rust that sits on top of an existing directory on any
filesystem and saves disk space without slowing down writes. It decides per
file whether compression is worth it, and compresses with zstd after the file
is closed, while the CPU is idle.

## Goals

- Works over any Linux filesystem. Nothing may depend on extended attributes,
  hard links, stable inode numbers, case-sensitive names or Unix permissions
  of the filesystem below.
- Programs see normal files: sizes, times, permissions, hard links, `mmap`,
  random access and appends behave as on the filesystem below.
- A crash at any moment leaves the old or the new version of a file.
- Data is never locked in: `zstd -d < file` unpacks a compressed file.

## Non-goals

- Changing the source directory directly while it is mounted.
- Deduplication, encryption, compressing directories or names.
- Compressing part of a file, or files that are open.
- Real-time compression on write.

## Approaches considered

1. **Whole file swapped after close (chosen).** Files are written as they are.
   A compressed copy replaces the file later. Writes run at full speed; the
   price is unpacking a compressed file before it can be changed.
2. Compress each block on write. Saves space at once, but slows writes and
   needs its own block allocator and crash recovery. The request was for
   compression after close.
3. A block device or container file under the mount. Would not be a layer over
   an existing filesystem.

## Behaviour

**Use.** `squeezefs DIR` mounts over the directory itself. `squeezefs SOURCE
MOUNTPOINT` keeps them apart. Existing files keep working.
`squeezefs status DIR` shows the space saved, `squeezefs compress PATH`
compresses now, `squeezefs decompress DIR` turns an unmounted directory back
into plain files (added: the way out).

**When.** A file is queued when its last handle closes. It is compressed once
it stayed closed for 5 s (`--delay`) and other programs use less than 25 % of
the CPU (`--idle-threshold`), measured from `/proc/stat` minus our own use.
PSI is not required. The worker runs as `SCHED_IDLE` with idle I/O priority
and pauses between 128 KiB pieces when the machine gets busy. A file that is
changed again after it was compressed waits 4 times longer each time, up to
1024 times the delay, so logs are not recompressed all the time.

**Whether.** Skipped: 4 KiB and smaller, more than one hard link, `nodatacow`,
append-only and immutable files, and files whose owner or attributes cannot be
kept. Otherwise four 64 KiB samples are compressed at level 1. If they save at
least 10 % (`--min-saving`) the whole file is compressed at level 9
(`--level`) and the result is kept only if it saves at least 10 % in 4 KiB
blocks. A "no" is remembered in memory until the file changes; asking again
after a remount costs only the samples.

**Changing a compressed file.** Opening it for writing unpacks it first.
Opening it with `O_TRUNC` just replaces it with an empty file.

## On-disk format

A valid zstd stream in the zstd *seekable format*:

| Part | Content |
|---|---|
| Header, 32 bytes | skippable frame `0x184D2A5C`, length 24: `SQUEEZFS`, version `1`, log2 of piece size `17`, 6 zero bytes, file size as u64 LE |
| Data | one zstd frame with checksum per 128 KiB piece |
| Seek table | standard seekable-format table; entry 0 is the header (32 bytes, 0 unpacked) |

The header is the only mark of a compressed file. If a program stores a file
that begins with this header itself (say, a backup of the source directory),
it is wrapped in a compressed file on close, so it reads back unchanged.

## Safety rules

- Temporary files live in `.squeezefs/` in the source root, hidden from the
  mount and emptied at mount. They are written, synced, read back and compared
  before `rename()` over the original. After unpacking, the directory is
  synced too, so a later `fsync` of the file really is durable.
- A swap happens only if the file was not opened for writing or changed since
  compression began. The parent directory keeps its modification time.
- Where a file cannot be swapped (another device, hard links made outside, or
  an owner we cannot restore), unpacking rewrites it in place. That is the one
  case that is not crash-safe.
- Linking a compressed file unpacks it first: hard-linked files stay plain.
- One squeezefs per source: `flock` on the source directory.

## Structure

`format` (on-disk format), `policy` (is it worth it), `idle` (CPU load),
`lower` (system calls on the source directory), `tree` (inode numbers and
names), `engine` (open, unpack, compress, swap), `worker` (queue), `fs` (FUSE
requests), `tools` (commands), `main`.

Inode numbers are our own, tied to names. The `(device, inode)` pair of the
filesystem below is used only to join hard links, because FAT renumbers.
On a case-insensitive filesystem, names that differ in case share one inode.

## Left to the builder

Test layout, error texts, cache sizes. Rust 2024, `fuser`, `zstd`, `rustix`,
`clap`.
