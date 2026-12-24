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
   A compressed copy replaces the file later. Writes cost no more than FUSE
   itself does; the price is unpacking a compressed file before it can be
   changed.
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
PSI is not required. The worker runs at nice 19 with the lowest best-effort I/O
priority and pauses between 128 KiB pieces when the machine gets busy. Not
`SCHED_IDLE` or idle I/O priority: the worker shares locks with the threads
that answer programs, and could then hold one without ever getting to run. A file that is
changed again after it was compressed waits 4 times longer each time, up to
1024 times the delay, so logs are not recompressed all the time.

**Whether.** Skipped: 4 KiB and smaller, more than one hard link, `nodatacow`,
append-only and immutable files, and files whose owner or attributes cannot be
kept. Otherwise four 64 KiB samples are compressed at level 1. If they save at
least 10 % (`--min-saving`) the whole file is compressed at level 9
(`--level`) and the result is kept only if it saves at least 10 % in 4 KiB
blocks. A "no" is remembered in the folder's `checked` list until the file is
opened for writing, or has another size or modification time.

**Changing a compressed file.** Opening it for writing unpacks it first.
Opening it with `O_TRUNC` just replaces it with an empty file.

**Lists in every folder** (asked for by the user). Each folder that has
something to record gets a hidden folder `.squzefs` with two text files:

- `compressed`: files that must be unpacked before use. One per line: real
  size, stored size, modification time, name.
- `checked`: files that were checked and are not worth compressing. One per
  line: size, modification time, name.

Fields are separated by tabs; backslash, tab and newline in names are written
as `\\`, `\t`, `\n`. An entry counts only while size and modification time
still match, so a changed file is checked again. For a file in neither list the
header in the file decides. The lists therefore save work but are never the
only source of truth: a crash, a lost list or a file moved while unmounted
cannot damage data. They are written by the worker and at unmount.

`.squzefs` is visible in the source directory but not through the mount, so
`git`, backups and `rm -r` do not meet it. Removing a folder removes its
`.squzefs`.

## On-disk format

A valid zstd stream in the zstd *seekable format*:

| Part | Content |
|---|---|
| Header, 32 bytes | skippable frame `0x184D2A5C`, length 24: `SQUEEZFS`, version `1`, log2 of piece size `17`, 6 zero bytes, file size as u64 LE |
| Data | one zstd frame with checksum per 128 KiB piece |
| Seek table | standard seekable-format table; entry 0 is the header (32 bytes, 0 unpacked) |

If a program stores a file
that begins with this header itself (say, a backup of the source directory),
it is wrapped in a compressed file on close, so it reads back unchanged.

## Safety rules

- Temporary files live in the `.squzefs` folder next to the file, so a swap
  never crosses filesystems or btrfs subvolumes. Leftovers of a crash are
  removed when the folder is next used. They are written, synced, read back and compared
  before `rename()` over the original. After unpacking, the directory is
  synced too, so a later `fsync` of the file really is durable.
- A swap happens only if the file was not opened for writing or changed since
  compression began. The parent directory keeps its modification time.
- Where a file cannot be swapped (hard links made outside, a read-only folder,
  or an owner we cannot restore), unpacking rewrites it in place. That is the one
  case that is not crash-safe, so nothing may be lost there:
  - What needs more room is written first, behind the old content. If the disk is
    full, that is cut off again, and the file is as it was. Copy-on-write
    filesystems such as btrfs need room for the rest too, so there it can still
    fail halfway if the disk is just full enough. This was seen in tests.
  - The header is written last. Until then the file says that it is compressed,
    so reading it gives an error and not a mix.
  - Until the end, the content also exists as `saved-…-<name>` in the `.squzefs`
    folder. If something fails halfway, it stays there, and nothing but removing
    the folder itself deletes it.
- Linking a compressed file unpacks it first: hard-linked files stay plain.
- One squeezefs per source: `flock` on the source directory.

## Structure

`format` (on-disk format), `policy` (is it worth it), `idle` (CPU load),
`lower` (system calls on the source directory), `index` (the two lists of a
folder), `tree` (inode numbers and
names), `engine` (open, unpack, compress, swap), `worker` (queue), `fs` (FUSE
requests), `tools` (commands), `main`.

Inode numbers are our own, tied to names. The `(device, inode)` pair of the
filesystem below is used only to join hard links, because FAT renumbers.
On a case-insensitive filesystem, names that differ in case share one inode.

## License

MIT (asked for by the user).

## Left to the builder

Test layout, error texts, cache sizes. Rust 2024, `fuser`, `zstd`, `rustix`,
`clap`.
