# squeezefs

[![CI](https://github.com/andpushkin/squeezefs/actions/workflows/ci.yml/badge.svg)](https://github.com/andpushkin/squeezefs/actions/workflows/ci.yml)
[Website](https://andpushkin.github.io/squeezefs/)

A compressing layer for any Linux filesystem. It mounts over a directory. Files
are saved as they are, at the speed of the disk. Later, while the processor is
idle, they are compressed with zstd, those that become at least 30 % smaller.
All others are left alone.

It is a FUSE filesystem in Rust. Programs see normal files; the filesystem below
only needs to store files and folders.

## Install

On Debian 11, Ubuntu 22.04 and later, on x86-64 and arm64, add the
[apt repository](https://andpushkin.github.io/squeezefs/apt/):

```sh
curl -fsSL https://andpushkin.github.io/squeezefs/apt/squeezefs.gpg | sudo tee /usr/share/keyrings/squeezefs.gpg >/dev/null
curl -fsSL https://andpushkin.github.io/squeezefs/apt/squeezefs.sources | sudo tee /etc/apt/sources.list.d/squeezefs.sources >/dev/null
sudo apt update && sudo apt install squeezefs
```

From then on it is updated with the rest of the system. To remove both:
`sudo apt remove squeezefs && sudo rm /etc/apt/sources.list.d/squeezefs.sources /usr/share/keyrings/squeezefs.gpg`.

For others, each [release](https://github.com/andpushkin/squeezefs/releases) has
packages for x86-64 and arm64:

| | |
|---|---|
| Debian, Ubuntu without the repository | `sudo apt install ./squeezefs_*.deb` |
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
squeezefs compress ~/data         # do not wait, compress now
fusermount3 -u ~/data             # unmount
squeezefs decompress ~/data       # unmounted: back to plain files, for good
```

Files that are already in the directory keep working. They are compressed after
their next use, or all at once with `squeezefs compress`.

| Option | Default | |
|---|---|---|
| `--level` | 5 | zstd level, 1 to 22. Reading is as fast at any level. 9 saves about 2 % more and needs 70 % more time |
| `--delay` | 5 | seconds a file must stay closed first |
| `--idle-threshold` | 25 | compress only while other programs use less than this percentage of all processors |
| `--min-saving` | 30 | percentage by which a file must become smaller, otherwise it is left alone |
| `--allow-other` | off | let other users in, needs root or `user_allow_other` in `/etc/fuse.conf` |
| `--write-cache` | off | write into memory first, see below |
| `--no-busy-wait` | off | sleep between requests: saves a little energy, much slower |
| `--recheck` | off | look into every file once instead of relying on the lists, see below |
| `-o` | | options as in `/etc/fstab`, see below |
| `-f`, `-v` | off | stay in the foreground, say what happens to each file |

For a directory with files of several users, mount as root with `--allow-other`.

### A permanent folder, in `/etc/fstab`

Add one line for each folder. The path is there twice, because the folder is
mounted over itself:

```
/home/me/data  /home/me/data  squeezefs  allow_other,nofail  0  0
```

Then mount it now. After the next start of the computer it is there by itself:

```sh
sudo systemctl daemon-reload      # if there is systemd
sudo mount /home/me/data
```

| | |
|---|---|
| `allow_other` | needed: without it only root can enter the folder. Who may do what is still up to the permissions of the files |
| `nofail` | the computer also starts if this folder cannot be mounted |
| `level=9`, `min_saving=20`, `delay=60`, … | all options from above, with `_` instead of `-` |
| `ro`, `noatime`, `noexec` | as for any filesystem. With `ro` nothing is compressed |
| `suid`, `dev` | allow set-user-ID programs and device files. Without these options they have no effect here. With `suid` writing is slower |

- To show the files somewhere else, write that folder second. If the first is on
  another disk, wait for it:
  `/mnt/disk/store  /home/me/data  squeezefs  allow_other,nofail,x-systemd.requires-mounts-for=/mnt/disk  0  0`
- Write a space in a path as `\040`.
- `sudo umount /home/me/data` unmounts it. To stop using squeezefs, remove the
  line, unmount, and run `sudo squeezefs decompress /home/me/data`.
- Without a package, `mount` has to find the program first. It should not be in
  a home folder:

  ```sh
  sudo install squeezefs /usr/local/bin/
  sudo ln -s /usr/local/bin/squeezefs /sbin/mount.squeezefs
  ```

Folders in `/etc/fstab` are mounted by root, so they get the full speed from the
next section without doing anything.

### Full speed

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
- **Not worth it:** if a file does not become 30 % smaller, it stays as it is, and
  a hash of its size and samples is saved. It is not tried again, also not after
  it was saved again with the same content.
- **Processors:** pieces of 128 KiB are compressed and unpacked on all processors
  at once. In the background only while nothing else runs; as soon as another
  program needs a processor, squeezefs keeps to a quarter of them, and above 25 %
  it stops.
- **Reading** unpacks only the 128 KiB pieces that are needed.
- **Changing** a compressed file unpacks all of it first. It is compressed again
  later, and each time it waits longer, so that logs are not compressed all day.
- **Not compressed:** files up to 8 KiB, files with several hard links, files
  that are open, and files whose owner or attributes could not be kept. Of the
  files that can become smaller, a quarter to a third are between 4 and 8 KiB,
  but they give only 0.5 to 5 % of the savings.

### `.squzefs`

Each folder with something to remember has a hidden folder `.squzefs` with two
text files:

- `compressed`: files that must be unpacked before use
- `checked`: files that were tried and are not worth compressing, with their hash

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
are then stored in 134 MB (66 % saved):

| | from `/etc/fstab` or as root | as another user | without squeezefs |
|---|---|---|---|
| Write a large file | 1740 MB/s | 375 MB/s | 1700 MB/s |
| Read a large file | 5400 MB/s | 3200 MB/s | 5100 MB/s |
| Copy 2861 files into it | 240 MB/s | 190 MB/s | 800 MB/s |
| Read them, not compressed | 620 MB/s | 560 MB/s | 4100 MB/s |
| Read them, compressed | 300 MB/s | 280 MB/s | |
| Read them again, compressed | 850 MB/s | 960 MB/s | |
| Compress all of them | 1.7 s | 1.7 s | |

With the capability from above, any user gets the first column. Without it,
`--write-cache` writes a large file at 520 MB/s, but reads many files slower.

So large files are as fast as without squeezefs. Small ones are not: opening and
closing each goes through another process, which is the price of FUSE. With files
in memory that looks largest, most disks are slower than that. Photos, video and
archives do not become smaller and only pay that price.

## Tests

```sh
cargo test                        # in a temporary directory
tests/any-fs.sh                   # on real filesystems in image files, uses sudo to mount
WITH_CAPABILITY=1 tests/any-fs.sh # the same while the kernel uses plain files itself
SQUEEZEFS_STRESS_SECONDS=600 cargo test --test stress
packaging/build.sh                # all packages for this processor, uses docker
packaging/test.sh                 # installs and uses them on several distributions
packaging/apt-repo.sh DIR *.deb   # a signed apt repository, as on the website
```

CI runs them on ext4, btrfs, xfs, f2fs, vfat, exfat, tmpfs and overlay, on x86-64
and arm64. `any-fs.sh` leaves out what your machine cannot make.

[The design](docs/superpowers/specs/2026-12-24-squeezefs-design.md) and
[what makes it fast](docs/superpowers/specs/2026-12-24-speed-design.md) have the
details and the reasons.

## License

[MIT](LICENSE)
