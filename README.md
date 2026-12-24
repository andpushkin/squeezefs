# squeezefs

[![CI](https://github.com/andpushkin/squeezefs/actions/workflows/ci.yml/badge.svg)](https://github.com/andpushkin/squeezefs/actions/workflows/ci.yml)
[Website](https://andpushkin.github.io/squeezefs/)

A compressing layer for any Linux filesystem. It mounts over a directory and
compresses the files in it with zstd, one by one, after they were closed and
while the processor is idle. Files that would not become smaller are left alone.

It is a FUSE filesystem in Rust. Programs see normal files; the filesystem below
only needs to store files and folders.

## Install

Each [release](https://github.com/andpushkin/squeezefs/releases) has packages for
x86-64 and arm64:

| | |
|---|---|
| Debian 11, Ubuntu 22.04 and later | `sudo apt install ./squeezefs_*.deb` |
| Fedora, RHEL 8 and later | `sudo dnf install ./squeezefs-*.rpm` |
| Arch Linux | `sudo pacman -U squeezefs-*.pkg.tar.zst` |
| Alpine | `sudo apk add --allow-untrusted ./squeezefs_*.apk` |
| Any other | one program without libraries in the `.tar.gz`, needs `fuse3` |

Or from the source, with `fuse3` from your distribution:

```sh
cargo install --git https://github.com/andpushkin/squeezefs
```

## Use

```sh
squeezefs ~/data                  # mounts over the directory itself
squeezefs ~/data ~/view           # or shows it somewhere else
squeezefs status ~/data           # how much is saved
squeezefs compress ~/data         # do not wait, compress now with all processors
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
| `--write-cache` | off | write into memory first, see below |
| `--no-busy-wait` | off | sleep between requests: saves a little energy, much slower |
| `--recheck` | off | look into every file once instead of relying on the lists, see below |
| `-f`, `-v` | off | stay in the foreground, say what happens to each file |

For a directory with files of several users, mount as root with `--allow-other`.

### Faster

The kernel can read and write plain files itself, without asking squeezefs for
each piece. It allows that only to root, or to a program with this capability:

```sh
sudo setcap cap_sys_admin+p "$(command -v squeezefs)"    # again after each update
```

squeezefs uses the capability for that one system call and nothing else. Without
it everything works, only slower. It has no effect over overlay and other
filesystems that are layers themselves.

Without the capability, `--write-cache` makes writing faster: data goes into
memory first. The price is that a full disk is reported only when a file is
closed or synced, and many programs do not look at that.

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
it. The lists only save work: a compressed file also says so itself. So lists can
be deleted while unmounted. If you moved or restored compressed files while
unmounted, mount once with `--recheck`, otherwise they can show their compressed
size until they are used.

### File format

A compressed file is a normal zstd file with an index (the *seekable format*).
Without squeezefs, `zstd -dc < file` unpacks it.

## Safety

- If the power fails while a file is compressed or unpacked, the file is there
  as it was before or after, never a mix. The same if the disk gets full.
- One exception: a compressed file that was given another hard link outside the
  mount, that is in a read-only folder, or whose owner cannot be set is unpacked
  in place when it is changed. If the power fails during that, the file can be
  damaged, and on btrfs, rarely, also if the disk gets full. Then its whole
  content is in `.squzefs/saved-…-<name>` in the same folder of the source
  directory, and a warning says so when the folder is next used.
- Every piece has a checksum. Damage is an I/O error, never wrong data.
- **Do not change the source directory from outside while it is mounted.** When
  it is mounted over itself, nobody can by accident.

## Is it worth it?

Not on a filesystem that already compresses, such as btrfs with `compress=zstd`:
little is left to save. Elsewhere it depends on the files. Measured on a phone
(Snapdragon 865, files in memory) with 397 MB of programs and C headers, which
are then stored in 128 MB (68 % saved):

| | squeezefs | without |
|---|---|---|
| Compress everything, level 9 | 3 s | |
| Write a large file | 370 MB/s | 1700 MB/s |
| Copy all files into it | 190 MB/s | 830 MB/s |
| Read all, compressed | 280 MB/s | |
| Read all, not compressed | 540 MB/s | 4600 MB/s |
| Read again, compressed | 890 MB/s | |
| Read again, not compressed | 1300 MB/s | 4600 MB/s |

This is without the capability from above. With `--write-cache` a large file is
written at 510 MB/s, but reading is slower.

The difference to the plain filesystem is the price of FUSE: requests go through
another process. With files in memory it looks largest, most disks are slower than
that. Photos, video and archives do not become smaller and only pay that price.

## Tests

```sh
cargo test                        # in a temporary directory
tests/any-fs.sh                   # on real filesystems in image files, uses sudo to mount
WITH_CAPABILITY=1 tests/any-fs.sh # the same while the kernel uses plain files itself
SQUEEZEFS_STRESS_SECONDS=600 cargo test --test stress
packaging/build.sh                # all packages for this processor, uses docker
packaging/test.sh                 # installs and uses them on several distributions
```

CI runs them on ext4, btrfs, xfs, f2fs, vfat, exfat, tmpfs and overlay, on x86-64
and arm64. `any-fs.sh` leaves out what your machine cannot make.

[The design](docs/superpowers/specs/2026-12-24-squeezefs-design.md) and
[what makes it fast](docs/superpowers/specs/2026-12-24-speed-design.md) have the
details and the reasons.

## License

[MIT](LICENSE)
