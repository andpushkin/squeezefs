# squeezefs

A compressing layer for any Linux filesystem. It mounts over a directory and
compresses the files in it with zstd, one by one, after they were closed and
while the processor is idle. Files that would not become smaller are left alone.

It is a FUSE filesystem in Rust. Programs see normal files; the filesystem below
only needs to store files and folders.

## Use

```sh
sudo apt install fuse3            # for fusermount3
cargo build --release
install -Dt ~/.local/bin target/release/squeezefs

squeezefs ~/data                  # mounts over the directory itself
squeezefs ~/data ~/view           # or shows it somewhere else
squeezefs status ~/data           # how much is saved
squeezefs compress ~/data         # do not wait, compress now
fusermount3 -u ~/data             # unmount
squeezefs decompress ~/data       # unmounted: back to plain files, for good
```

Files that are already in the directory keep working. They are compressed after
their next use, or all at once with `squeezefs compress`.

| Option | Default | |
|---|---|---|
| `--level` | 9 | zstd level, 1 to 22. Reading is as fast at any level |
| `--delay` | 5 | seconds a file must stay closed first |
| `--idle-threshold` | 25 | compress only while other programs use less than this percentage of all processors |
| `--min-saving` | 10 | percentage by which a file must become smaller |
| `--allow-other` | off | let other users in, needs root or `user_allow_other` in `/etc/fuse.conf` |
| `-f`, `-v` | off | stay in the foreground, say what happens to each file |

For a directory with files of several users, mount as root with `--allow-other`.

## How it works

- **Writing** goes straight to a plain file. When it was closed for 5 seconds
  and the processor is idle, four samples are compressed quickly. If that looks
  good, a compressed copy is made, read back, compared, and put in the place of
  the file with one `rename`. If the file is used for writing meanwhile, the copy
  is thrown away.
- **Reading** unpacks only the 128 KiB pieces that are needed.
- **Changing** a compressed file unpacks all of it first. It is compressed again
  later, and each time it waits longer, so that logs are not compressed all day.
- **Not compressed:** files up to 4 KiB, files with several hard links, files
  that are open, and files whose owner or attributes could not be kept.

### `.squzefs`

Each folder with something to remember has a hidden folder `.squzefs` with two
text files:

- `compressed`: files that must be unpacked before use
- `checked`: files that were tried and are not worth compressing

It does not show up in the mounted directory, only in the source directory below
it. The lists save work and nothing depends on them: a compressed
file also says so itself, so files can be moved and lists deleted while
unmounted.

### File format

A compressed file is a normal zstd file with an index (the *seekable format*).
Without squeezefs, `zstd -dc < file` unpacks it.

## Safety

- If the power fails while a file is compressed or unpacked, the file is there
  as it was before or after, never a mix. One exception: if a file was given another hard link outside the mount, or its
  folder is read-only, changing it unpacks it in place.
- Every piece has a checksum. Damage is an I/O error, never wrong data.
- **Do not change the source directory from outside while it is mounted.** When
  it is mounted over itself, nobody can by accident.

## Is it worth it?

Not on a filesystem that already compresses, such as btrfs with `compress=zstd`:
little is left to save. Elsewhere it depends on the files. Measured on a phone
(Snapdragon 865, files in memory) with 389 MB of programs and C headers:

| | |
|---|---|
| Stored in | 128 MB (67 % saved) |
| Compress everything, level 9 | 17 s |
| Write a large file | 140 MB/s, 1600 MB/s without squeezefs |
| Read all, compressed | 75 MB/s |
| Read all, not compressed | 150 MB/s |
| Read again, from the kernel's cache | 260 MB/s |

The difference to the plain filesystem is the price of FUSE: each request goes
through another process. Photos, video and archives do not become smaller and
only pay that price.

## Tests

```sh
cargo test                        # in a temporary directory
tests/any-fs.sh                   # on real filesystems in image files, uses sudo to mount
SQUEEZEFS_STRESS_SECONDS=600 cargo test --test stress
```

The tests pass on ext4, btrfs, vfat, tmpfs and overlay. `any-fs.sh` also knows
xfs, f2fs and exfat, which were not available where it was written.

[The design](docs/superpowers/specs/2026-12-24-squeezefs-design.md) has the
details and the reasons.

## License

[MIT](LICENSE)
