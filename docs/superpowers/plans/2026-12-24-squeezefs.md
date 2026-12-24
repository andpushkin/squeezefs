# squeezefs Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A FUSE layer over any directory that compresses closed files with zstd while the CPU is idle.

**Architecture:** A thin `fuser::Filesystem` calls an engine that keeps one shared open file per inode and a table of our own inode numbers. A single low-priority worker compresses queued files into a temporary file and swaps it in with `rename`.

**Tech Stack:** Rust 2024, fuser 0.23, zstd 0.14, rustix 1, clap 4.

**Spec:** `docs/superpowers/specs/2026-12-24-squeezefs-design.md`

## Global Constraints

- Must work over any Linux filesystem: no reliance on xattrs, hard links, stable inode numbers, case-sensitive names or Unix permissions below.
- A crash leaves the old or the new version of a file.
- Compressed files are valid zstd streams.
- Defaults: level 9, piece 128 KiB, delay 5 s, idle threshold 25 %, minimum saving 10 %, skip files of 4096 bytes or less.
- Every folder with something to record has `.squzefs/compressed` and `.squzefs/checked`; the name is exactly `.squzefs`. Never visible through the mount.
- The lists are hints checked against size and modification time; the header in the file decides otherwise.
- License: MIT.
- Lock order: file state, then tree, then folder index. Never go the other way.

## Review Focus

- Writing to a file while it is being compressed: the write wins and nothing is lost. (Task 5, `write_during_compression_wins`)
- A user's own file that begins with our header: reads back byte for byte. (Task 5, `file_that_looks_compressed_is_kept`)
- `a` and `A` on FAT are one file: no second state for it. (Task 4, `case_variants_share_one_inode`; Task 9 on vfat)
- A damaged compressed file: reading gives `EIO`, not wrong data or a crash. (Task 1, `damage_is_reported`)
- chmod to unreadable, or a read-only directory, on a compressed file as a normal user: size and content stay right. (Task 5, `chmod_unreadable_keeps_size`, `read_only_directory_can_still_be_written`)

---

### Task 1: On-disk format

**Files:** Create `src/lib.rs`, `src/format.rs`; tests inside `src/format.rs`.

**Interfaces — Produces:**
- `CHUNK: usize = 131072`, `HEADER_LEN: usize = 32`
- `logical_size(&File) -> io::Result<Option<u64>>`
- `Reader::open(File) -> io::Result<Reader>`, `.size() -> u64`, `.read_at(&self, &mut [u8], u64) -> io::Result<usize>`, `.file() -> &File`
- `pack(src: &File, dst: &File, level: i32, limit: u64, go_on: &mut dyn FnMut() -> bool) -> io::Result<Packed>`; `enum Packed { Done(u64), TooBig, Stopped }`
- `unpack(&Reader, dst: &File) -> io::Result<()>`; zero pieces become holes
- `same_content(&File, &Reader, go_on) -> io::Result<bool>`

- [ ] Tests first: `round_trip` (sizes 0, 1, CHUNK-1, CHUNK, CHUNK+1, 3*CHUNK+77), `random_reads_match`, `plain_zstd_unpacks_it` (runs `zstd -dc`), `stops_at_limit`, `can_be_stopped`, `damage_is_reported` (flip each region: header size, data, table, footer, truncate), `zeros_become_holes`
- [ ] Run `cargo test format`; expected: FAIL, functions missing
- [ ] Implement; global cache of 64 unpacked pieces shared by all readers
- [ ] Run `cargo test format`; expected: PASS. Commit.

### Task 2: Policy and idle detection

**Files:** Create `src/policy.rs`, `src/idle.rs`.

**Interfaces — Produces:**
- `policy::looks_compressible(&File, size: u64, min_saving: f64) -> io::Result<bool>`
- `policy::limit(size: u64, allocated: u64, min_saving: f64) -> u64`: largest useful compressed size
- `idle::CpuTimes { busy: u64, total: u64 }`, `CpuTimes::parse(&str) -> Option<CpuTimes>`
- `idle::load(before: CpuTimes, after: CpuTimes, own_ticks: u64) -> f64`
- `idle::Gate::new(threshold: f64)`, `.wait_idle(&mut self, stop: &dyn Fn() -> bool)`, `.pause_if_busy(&mut self, stop: &dyn Fn() -> bool)`; threshold >= 1.0 never waits

- [ ] Tests first: `text_is_worth_it`, `random_is_not`, `half_random_file_is_sampled_everywhere`, `limit_counts_blocks` (`limit(5000, 8192, 0.1) == 4096`), `sparse_file_limit_uses_allocated_size`, `parses_proc_stat`, `iowait_is_idle`, `own_use_is_not_load`
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 3: Source directory access

**Files:** Create `src/lower.rs`.

**Interfaces — Produces:**
- `HIDDEN: &str = ".squzefs"`; `.is_hidden(&OsStr) -> bool`
- `Lower::open(&Path) -> io::Result<Lower>`: opens, locks, probes case sensitivity; `.root() -> BorrowedFd`, `.case_insensitive() -> bool`
- `.hidden_dir(folder: &Path) -> io::Result<()>`: creates `.squzefs`, keeps the folder's times
- `.temp(folder: &Path) -> io::Result<Temp>` in `.squzefs`; `Temp { file: File, .. }` removes its file on drop
- `.clean_hidden(folder: &Path)`: removes temporary files of earlier runs; `.remove_hidden_if_alone(folder: &Path) -> io::Result<()>`: before `rmdir`
- `.swap_in(Temp, &Path) -> io::Result<File>`: rename over the path, keep the parent's times
- `copy_metadata(from: &File, to: &File) -> io::Result<()>`: owner, mode, xattrs, times; error if something cannot be kept
- `can_be_replaced(&File) -> bool`: false for immutable, append-only, nodatacow
- `Stamp { dev, ino, size, mtime, ctime }`, `Stamp::of(&Stat)`
- xattr helpers by path relative to the root, not following links

- [ ] Tests first: `swap_keeps_parent_times`, `second_open_is_refused`, `leftover_temp_files_are_removed`, `metadata_is_copied`, `hidden_folder_goes_with_its_folder`
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 3b: Folder lists

**Files:** Create `src/index.rs`.

**Interfaces — Produces:**
- `Index { compressed: BTreeMap<OsString, Compressed>, checked: BTreeMap<OsString, Checked> }`
- `Compressed { size: u64, stored: u64, mtime: Mtime }`, `Checked { size: u64, mtime: Mtime }`, `Mtime = (i64, u32)`
- `Index::load(&Lower, folder: &Path) -> Index` (missing or unreadable lines are skipped), `.save(&Lower, folder: &Path) -> io::Result<()>` (temporary file and rename)

- [ ] Tests first: `lists_survive_reload`, `strange_names_survive` (tab, newline, backslash, invalid UTF-8), `broken_lines_are_skipped`, `lists_are_readable_text` (literal expected file content)
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 4: Inode table

**Files:** Create `src/tree.rs`.

**Interfaces — Produces:** `Tree<T>` where `T` is per-inode data in an `Arc`:
- `lookup(parent, name, Id { dev, ino, linked: bool, kind }, same_file: &dyn Fn(&OsStr) -> bool, new: impl FnOnce() -> T) -> (u64, Arc<T>)`
- `get(ino) -> Option<Arc<T>>`, `path(ino) -> Option<PathBuf>` (relative, `.` for the root), `child(parent, name) -> Option<u64>`
- `forget(ino, n)`, `pin(ino)`, `unpin(ino)`, `unlink(parent, name)`, `link(ino, parent, name, Id)`, `rename(..)`, `exchange(..)`

- [ ] Tests first: `path_follows_directory_rename`, `hard_links_share_one_inode`, `reused_lower_number_is_not_confused`, `case_variants_share_one_inode`, `rename_over_replaces`, `forgotten_nodes_are_dropped`, `pinned_nodes_keep_their_path`
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 5: Engine

**Files:** Create `src/engine.rs`.

**Interfaces — Consumes:** Tasks 1-4. **Produces:** `Engine::new(Lower, Options) -> Engine`; `Options { level, min_saving, .. }`; `open`, `close`, `read`, `write`, `truncate`, `stat`, `compress(ino, &mut dyn FnMut() -> bool) -> io::Result<Outcome>`; `enum Outcome { Compressed, NotWorthIt, InUse, Skipped, Changed }`.

- [ ] Tests first (no mount, direct calls): `compress_then_read`, `size_is_the_real_size`, `write_unpacks`, `truncating_open_replaces`, `open_reader_sees_later_write`, `write_during_compression_wins`, `file_that_looks_compressed_is_kept`, `chmod_unreadable_keeps_size`, `read_only_directory_can_still_be_written`, `hard_link_unpacks_first`, `incompressible_is_remembered_until_changed`, `lists_name_compressed_and_checked_files`, `lists_follow_rename_and_delete`, `lost_lists_do_not_matter`, `stale_lists_do_not_matter`, `unlinked_open_file_can_be_written`
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 6: FUSE filesystem

**Files:** Create `src/fs.rs`, `tests/common/mod.rs`, `tests/mount.rs`.

**Interfaces — Consumes:** `Engine`. **Produces:** `Squeeze::new(Arc<Engine>)` implementing `fuser::Filesystem`; `mount_config(..) -> fuser::Config`; control xattrs `user.squeezefs.{stored,queue,compress}`.

- [ ] Tests first, on real mounts: file and directory operations, rename variants, symlinks, hard links, `mmap`, append, sparse seek, xattrs, open-unlinked, `.squzefs` hidden, `rmdir` and rename over a folder that has one, in-place mount, `du` smaller than size
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 7: Background worker

**Files:** Create `src/worker.rs`; extend `tests/mount.rs`.

**Interfaces — Produces:** `Worker::start(Arc<Engine>, delay, idle_threshold)`, stops on drop; `Engine` queue `push(ino)`, `len()`.

- [ ] Tests first: `closed_file_is_compressed`, `open_file_is_left_alone`, `busy_cpu_postpones`, `often_changed_file_waits_longer`, `unmount_does_not_wait_for_queue`
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 8: Command line

**Files:** Create `src/tools.rs`, `src/main.rs`, `tests/cli.rs`, `README.md`.

**Interfaces — Produces:** `squeezefs [OPTIONS] SOURCE [MOUNTPOINT]`, `status`, `compress`, `decompress`.

- [ ] Add `LICENSE` (MIT) and `license = "MIT"`.
- [ ] Tests first: `mounts_in_place_in_background`, `sigterm_unmounts`, `status_reports_savings`, `compress_command`, `decompress_restores_plain_files`, `refuses_second_mount`
- [ ] Run; expected: FAIL. Implement. Run; expected: PASS. Commit.

### Task 9: Any filesystem, under stress

**Files:** Create `tests/stress.rs`, `tests/any-fs.sh`.

- [ ] `stress.rs`: random operations against an in-memory model with compression running in between; `SQUEEZEFS_TEST_DIR` chooses the filesystem below
- [ ] `any-fs.sh` (root): runs all tests over ext4, btrfs, vfat, tmpfs and overlay images
- [ ] Run both; expected: every filesystem PASS (tests that need a missing feature skip by probing for it, and say so). Fix by failing test first. Commit.
