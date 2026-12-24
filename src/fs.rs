//! Answers the requests of the kernel.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    Config, Errno, FallocateFlags, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    InitFlags, IoctlFlags, KernelConfig, LockOwner, Mode, MountOption, OpenAccMode, OpenFlags, RenameFlags,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyLseek, ReplyOpen,
    ReplyStatfs, ReplyWrite, ReplyXattr, Request, SecurityContext, SessionACL, SetAttr, TimeOrNow, Whence,
    WriteFlags, XattrFlags,
};
use rustix::fs as rfs;

use crate::engine::{Creation, Engine, Entry, Outcome, Owner};
use crate::lower::{Meta, Time};

/// How long the kernel may remember names and metadata
const TTL: Duration = Duration::from_secs(1);

/// All handles of a file are the same to us, see `engine`.
const FILE: FileHandle = FileHandle(0);

/// What libfuse uses for the number of a directory entry that is not known yet
const UNKNOWN_INO: INodeNo = INodeNo(0xffff_ffff);

/// Read: the size a file takes when compressed. Fails if it is not compressed.
pub const STORED: &str = "user.squeezefs.stored";
/// Read on any file: how many files wait to be compressed
pub const QUEUE: &str = "user.squeezefs.queue";
/// Set: compress this file now
pub const COMPRESS: &str = "user.squeezefs.compress";
const OURS: &str = "user.squeezefs.";

pub struct Squeeze {
    engine: Arc<Engine>,
    folders: Mutex<HashMap<u64, Vec<Entry>>>,
    next_folder: AtomicU64,
}

impl Squeeze {
    pub fn new(engine: Arc<Engine>) -> Squeeze {
        Squeeze { engine, folders: Mutex::default(), next_folder: AtomicU64::new(1) }
    }
}

pub fn mount_config(source: &Path, allow_other: bool) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(source.display().to_string()),
        MountOption::Subtype("squeezefs".to_string()),
        MountOption::DefaultPermissions,
    ];
    config.acl = if allow_other { SessionACL::All } else { SessionACL::Owner };
    let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
    // More than one, because some requests take long
    config.n_threads = Some(processors.clamp(4, 16));
    config.clone_fd = true;
    config
}

fn code(error: io::Error) -> Errno {
    match error.raw_os_error() {
        Some(errno) => Errno::from_i32(errno),
        None => {
            log::error!("{error}");
            Errno::EIO
        }
    }
}

fn system_time((seconds, nanos): Time) -> SystemTime {
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let start = SystemTime::UNIX_EPOCH;
    let time = if seconds < 0 { start.checked_sub(whole) } else { start.checked_add(whole) };
    time.and_then(|time| time.checked_add(Duration::from_nanos(nanos.into()))).unwrap_or(start)
}

fn timespec(time: Option<TimeOrNow>) -> rfs::Timespec {
    let special = |tv_nsec| rfs::Timespec { tv_sec: 0, tv_nsec };
    match time {
        None => special(rfs::UTIME_OMIT),
        Some(TimeOrNow::Now) => special(rfs::UTIME_NOW),
        Some(TimeOrNow::SpecificTime(time)) => match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => rfs::Timespec { tv_sec: after.as_secs() as i64, tv_nsec: after.subsec_nanos() as _ },
            Err(before) => {
                let before = before.duration();
                let nanos = (1_000_000_000 - before.subsec_nanos()) % 1_000_000_000;
                let seconds = before.as_secs() as i64 + i64::from(nanos > 0);
                rfs::Timespec { tv_sec: -seconds, tv_nsec: nanos as _ }
            }
        },
    }
}

fn kind(kind: rfs::FileType) -> FileType {
    match kind {
        rfs::FileType::Directory => FileType::Directory,
        rfs::FileType::Symlink => FileType::Symlink,
        rfs::FileType::Fifo => FileType::NamedPipe,
        rfs::FileType::Socket => FileType::Socket,
        rfs::FileType::CharacterDevice => FileType::CharDevice,
        rfs::FileType::BlockDevice => FileType::BlockDevice,
        _ => FileType::RegularFile,
    }
}

fn attr(ino: u64, meta: &Meta) -> FileAttr {
    FileAttr {
        ino: INodeNo(ino),
        size: meta.size,
        blocks: meta.blocks,
        atime: system_time(meta.atime),
        mtime: system_time(meta.mtime),
        ctime: system_time(meta.ctime),
        crtime: SystemTime::UNIX_EPOCH,
        kind: kind(meta.kind()),
        perm: (meta.mode & 0o7777) as u16,
        nlink: meta.nlink,
        uid: meta.uid,
        gid: meta.gid,
        rdev: meta.rdev,
        blksize: meta.blksize,
        flags: 0,
    }
}

fn owner(owner: fuser::Owner) -> Owner {
    Owner { uid: owner.uid, gid: owner.gid }
}

fn writes(flags: OpenFlags) -> bool {
    flags.acc_mode() != OpenAccMode::O_RDONLY
}

fn answer(reply: ReplyEmpty, result: io::Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(code(error)),
    }
}

fn answer_entry(reply: ReplyEntry, result: io::Result<(u64, Meta)>) {
    match result {
        // Numbers are never used again, so the generation is always the same
        Ok((ino, meta)) => reply.entry(&TTL, &attr(ino, &meta), Generation(0)),
        Err(error) => reply.error(code(error)),
    }
}

fn answer_xattr(reply: ReplyXattr, size: u32, result: io::Result<Vec<u8>>) {
    match result {
        Ok(value) if size == 0 => reply.size(value.len() as u32),
        Ok(value) if value.len() > size as usize => reply.error(Errno::ERANGE),
        Ok(value) => reply.data(&value),
        Err(error) => reply.error(code(error)),
    }
}

impl Filesystem for Squeeze {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        for wish in [InitFlags::FUSE_ATOMIC_O_TRUNC, InitFlags::FUSE_PARALLEL_DIROPS] {
            // Works without them too
            let _ = config.add_capabilities(wish);
        }
        Ok(())
    }

    fn destroy(&self) {
        self.engine.save_lists();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        answer_entry(reply, self.engine.lookup(parent.0, name));
    }

    fn forget(&self, _req: &Request, ino: INodeNo, lookups: u64) {
        self.engine.forget(ino.0, lookups);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.engine.stat(ino.0) {
            Ok(meta) => reply.attr(&TTL, &attr(ino.0, &meta)),
            Err(error) => reply.error(code(error)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let change = || {
            if let Some(size) = changes.size {
                self.engine.truncate(ino.0, size)?;
            }
            if changes.uid.is_some() || changes.gid.is_some() {
                self.engine.set_owner(ino.0, changes.uid, changes.gid)?;
            }
            // After the owner, because changing that clears some bits
            if let Some(mode) = changes.mode {
                self.engine.set_mode(ino.0, mode.bits().into())?;
            }
            if changes.atime.is_some() || changes.mtime.is_some() {
                let times = rfs::Timestamps {
                    last_access: timespec(changes.atime),
                    last_modification: timespec(changes.mtime),
                };
                self.engine.set_times(ino.0, &times)?;
            }
            self.engine.stat(ino.0)
        };
        match change() {
            Ok(meta) => reply.attr(&TTL, &attr(ino.0, &meta)),
            Err(error) => reply.error(code(error)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.engine.read_link(ino.0) {
            Ok(target) => reply.data(&target),
            Err(error) => reply.error(code(error)),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        kind: FileType,
        mode: Mode,
        _umask: Mode,
        rdev: u32,
        by: fuser::Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let kind = match kind {
            FileType::NamedPipe => rfs::FileType::Fifo,
            FileType::Socket => rfs::FileType::Socket,
            FileType::CharDevice => rfs::FileType::CharacterDevice,
            FileType::BlockDevice => rfs::FileType::BlockDevice,
            _ => rfs::FileType::RegularFile,
        };
        let mode = mode.bits().into();
        answer_entry(reply, self.engine.make_node(parent.0, name, kind, mode, rdev.into(), owner(by)));
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _umask: Mode,
        by: fuser::Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        answer_entry(reply, self.engine.make_dir(parent.0, name, mode.bits().into(), owner(by)));
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer(reply, self.engine.unlink(parent.0, name));
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer(reply, self.engine.remove_dir(parent.0, name));
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        by: fuser::Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        answer_entry(reply, self.engine.make_symlink(parent.0, name, target, owner(by)));
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _by: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let flags = rfs::RenameFlags::from_bits_retain(flags.bits());
        answer(reply, self.engine.rename(parent.0, name, new_parent.0, new_name, flags));
    }

    fn link(&self, _req: &Request, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        answer_entry(reply, self.engine.link(ino.0, parent.0, name));
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        match self.engine.open(ino.0, writes(flags), flags.0 & libc::O_TRUNC != 0) {
            // The kernel still drops its copy if size or time are not as before
            Ok(()) => reply.opened(FILE, FopenFlags::FOPEN_KEEP_CACHE),
            Err(error) => reply.error(code(error)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _umask: Mode,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        by: fuser::Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let how = Creation {
            mode: mode.bits().into(),
            write: writes(flags),
            exclusive: flags.0 & libc::O_EXCL != 0,
            truncate: flags.0 & libc::O_TRUNC != 0,
        };
        match self.engine.create(parent.0, name, how, owner(by)) {
            Ok((ino, meta)) => {
                reply.created(&TTL, &attr(ino, &meta), Generation(0), FILE, FopenFlags::FOPEN_KEEP_CACHE);
            }
            Err(error) => reply.error(code(error)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        thread_local! {
            static BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        }
        BUFFER.with_borrow_mut(|buf| {
            let size = size as usize;
            if buf.len() < size {
                buf.resize(size, 0);
            }
            match self.engine.read(ino.0, &mut buf[..size], offset) {
                Ok(n) => reply.data(&buf[..n]),
                Err(error) => reply.error(code(error)),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.engine.write(ino.0, data, offset) {
            Ok(()) => reply.written(data.len() as u32),
            Err(error) => reply.error(code(error)),
        }
    }

    fn flush(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        answer(reply, self.engine.flush(ino.0));
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.engine.close(ino.0, writes(flags));
        reply.ok();
    }

    fn fsync(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, datasync: bool, reply: ReplyEmpty) {
        answer(reply, self.engine.sync(ino.0, datasync));
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let handle = self.next_folder.fetch_add(1, Ordering::Relaxed);
        reply.opened(FileHandle(handle), FopenFlags::empty());
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let mut folders = self.folders.lock().unwrap();
        // From the start means that the program wants to see changes
        if offset == 0 || !folders.contains_key(&fh.0) {
            drop(folders);
            let entries = match self.engine.entries(ino.0) {
                Ok(entries) => entries,
                Err(error) => return reply.error(code(error)),
            };
            folders = self.folders.lock().unwrap();
            folders.insert(fh.0, entries);
        }
        let entries = &folders[&fh.0];
        let dots = [(ino.0, "."), (self.engine.parent(ino.0), "..")];
        let dots = dots.iter().map(|(ino, name)| (INodeNo(*ino), FileType::Directory, OsStr::new(name)));
        let entries = entries
            .iter()
            .map(|(ino, of, name)| (ino.map_or(UNKNOWN_INO, INodeNo), kind(*of), name.as_os_str()));
        for (at, (ino, kind, name)) in (1..).zip(dots.chain(entries)).skip(offset as usize) {
            if reply.add(ino, at, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.folders.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn fsyncdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        answer(reply, self.engine.sync_folder(ino.0));
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match rfs::fstatvfs(self.engine.lower().root()) {
            Ok(s) => reply.statfs(
                s.f_blocks,
                s.f_bfree,
                s.f_bavail,
                s.f_files,
                s.f_ffree,
                s.f_bsize as u32,
                s.f_namemax as u32,
                s.f_frsize as u32,
            ),
            Err(error) => reply.error(code(error.into())),
        }
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        flags: XattrFlags,
        _position: u32,
        _kill_sgid: bool,
        reply: ReplyEmpty,
    ) {
        let text = name.to_string_lossy();
        if text == COMPRESS {
            let go_on = &mut || !self.engine.queue().stopped();
            return match self.engine.compress(ino.0, go_on) {
                Ok(Outcome::InUse | Outcome::Changed) => reply.error(Errno::EBUSY),
                Ok(_) => reply.ok(),
                Err(error) => reply.error(code(error)),
            };
        }
        if text.starts_with(OURS) {
            return reply.error(Errno::EPERM);
        }
        if text.starts_with("system.posix_acl_") {
            // The kernel would not check them on this mount
            return reply.error(Errno::EOPNOTSUPP);
        }
        answer(reply, self.engine.set_xattr(ino.0, name, value, flags.bits() as u32));
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let value = if name == STORED {
            match self.engine.stored_size(ino.0) {
                Ok(Some(size)) => Ok(size.to_string().into_bytes()),
                Ok(None) => return reply.error(Errno::ENODATA),
                Err(error) => Err(error),
            }
        } else if name == QUEUE {
            Ok(self.engine.waiting().to_string().into_bytes())
        } else {
            self.engine.get_xattr(ino.0, name)
        };
        answer_xattr(reply, size, value);
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        answer_xattr(reply, size, self.engine.list_xattrs(ino.0));
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer(reply, self.engine.remove_xattr(ino.0, name));
    }

    fn ioctl(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: IoctlFlags,
        _cmd: u32,
        _in_data: &[u8],
        _out_size: u32,
        reply: ReplyIoctl,
    ) {
        reply.error(Errno::ENOTTY);
    }

    fn fallocate(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: FallocateFlags,
        reply: ReplyEmpty,
    ) {
        let mode = rfs::FallocateFlags::from_bits_retain(mode.bits() as u32);
        answer(reply, self.engine.allocate(ino.0, offset, length, mode));
    }

    fn lseek(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, whence: Whence, reply: ReplyLseek) {
        match self.engine.seek(ino.0, offset, whence == Whence::Data) {
            Ok(offset) => reply.offset(offset),
            Err(error) => reply.error(code(error)),
        }
    }
}
