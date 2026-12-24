//! Answers the requests of the kernel.
//!
//! One thread takes them. It does everything that is quick itself, see `Shared::answer`, and
//! gives the rest to helpers, so that nobody has to wait for the work of somebody else.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use fuser::{
    Config, CopyFileRangeFlags, Errno, FallocateFlags, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, InitFlags, IoctlFlags, KernelConfig, LockOwner, Mode, MountOption, OpenAccMode, OpenFlags,
    RenameFlags, ReplyAttr, ReplyCopyFileRange, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
    ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request,
    SecurityContext, SessionACL, SetAttr, TimeOrNow, Whence, WriteFlags, XattrFlags,
};
use rustix::fs as rfs;

use crate::direct::{self, DirectFile};
use crate::engine::{Creation, Direct, Engine, Entry, Opened, Outcome, Owner, quickly};
use crate::helpers::Slow;
use crate::lower::{Meta, Time, can_tell_use};
use crate::pace::Pace;

/// How long the kernel may remember names and metadata. Only we change them, and the kernel
/// knows about nearly all of that. This is for what somebody else did against the advice.
const TTL: Duration = Duration::from_secs(60);
/// Where several names mean the same, the kernel does not know that a change of one is one of all.
const TTL_SHORT: Duration = Duration::from_secs(1);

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

pub struct Wishes {
    /// Let other users in
    pub allow_other: bool,
    /// Programs write into memory only, the data follows later
    pub write_cache: bool,
    /// Wait for the next request without sleeping, see `pace`
    pub busy_wait: bool,
    /// Like `ro` and `noatime`
    pub flags: Vec<MountOption>,
}

impl Default for Wishes {
    fn default() -> Wishes {
        Wishes { allow_other: false, write_cache: false, busy_wait: true, flags: Vec::new() }
    }
}

/// The kinds of work that differ in how long they take
#[derive(Clone, Copy)]
enum Kind {
    Metadata,
    /// Reading a folder, in which many files are looked up. In bytes that is what they fill.
    Folder,
    Read,
    Write,
    /// Never done by the thread that takes the requests
    Long,
}

impl Kind {
    /// It had to wait for something if it takes longer.
    fn expected(self, bytes: usize) -> Duration {
        match self {
            Kind::Metadata => Duration::from_micros(300),
            // 10 µs for a file
            Kind::Folder => Duration::from_micros(500) + Duration::from_nanos(50) * bytes as u32,
            _ => Duration::from_micros(500) + Duration::from_nanos(12) * bytes as u32,
        }
    }
}

/// The connection to the kernel, once it is there
struct Link {
    device: Arc<OwnedFd>,
    notifier: fuser::Notifier,
}

struct Shared {
    engine: Arc<Engine>,
    link: OnceLock<Link>,
    pace: Pace,
    slow: [Slow; 4],
    /// How many requests were answered at once, and how many by helpers
    count: [AtomicU64; 2],
    /// What programs that read a folder saw at the beginning
    folders: Mutex<HashMap<u64, Arc<Vec<Entry>>>>,
    next_folder: AtomicU64,
    /// Whether the kernel may use plain files itself
    direct: AtomicBool,
    write_cache: bool,
    /// Programs can run with the rights of their owner
    suid: bool,
    ttl: Duration,
    /// The kernel can remember that a name does not exist
    remember_missing: bool,
    /// Closing a file below can fail
    flush: bool,
    /// Who we are
    user: u32,
    /// Whether `Claim` works in the source
    can_tell_use: OnceLock<bool>,
}

pub struct Squeeze(Arc<Shared>);

/// Mounts and gets ready to answer. Starts no threads.
pub fn mount(
    engine: Arc<Engine>,
    source: &Path,
    mountpoint: &Path,
    wishes: &Wishes,
) -> io::Result<fuser::Session<Squeeze>> {
    let ignores_case = engine.lower().case_insensitive();
    let shared = Arc::new(Shared {
        link: OnceLock::new(),
        pace: Pace::default(),
        slow: Default::default(),
        count: Default::default(),
        folders: Mutex::default(),
        next_folder: AtomicU64::new(1),
        direct: AtomicBool::new(direct::is_allowed()),
        write_cache: wishes.write_cache,
        suid: wishes.flags.contains(&MountOption::Suid),
        ttl: if ignores_case { TTL_SHORT } else { TTL },
        remember_missing: !ignores_case,
        flush: engine.lower().closing_can_fail(),
        user: rustix::process::geteuid().as_raw(),
        can_tell_use: OnceLock::new(),
        engine,
    });
    let config = mount_config(source, wishes);
    let session = fuser::Session::new(Squeeze(shared.clone()), mountpoint, &config)?;
    let device = Arc::new(session.as_fd().try_clone_to_owned()?);
    // Fewer would take the processor from the program we work for
    if wishes.busy_wait && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 4) {
        shared.pace.start(device.try_clone()?)?;
    }
    let notifier = session.notifier();
    let _ = shared.link.set(Link { device, notifier: notifier.clone() });
    shared.engine.when_swapped(move |ino| {
        // Only the metadata, the content is the same. Fails if the kernel does not know the file.
        let _ = notifier.inval_inode(INodeNo(ino), -1, 0);
    });
    Ok(session)
}

fn mount_config(source: &Path, wishes: &Wishes) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(source.display().to_string()),
        MountOption::Subtype("squeezefs".to_string()),
        MountOption::DefaultPermissions,
    ];
    config.mount_options.extend(wishes.flags.iter().cloned());
    config.acl = if wishes.allow_other { SessionACL::All } else { SessionACL::Owner };
    // The kernel would give requests to several in turn, so that all are half asleep
    config.n_threads = Some(1);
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

fn answer_xattr(reply: ReplyXattr, size: u32, result: io::Result<Vec<u8>>) {
    match result {
        Ok(value) if size == 0 => reply.size(value.len() as u32),
        Ok(value) if value.len() > size as usize => reply.error(Errno::ERANGE),
        Ok(value) => reply.data(&value),
        Err(error) => reply.error(code(error)),
    }
}

impl Shared {
    /// Does some work and answers a request with the result.
    ///
    /// If that can take long, helpers do it: work that says so when it is called through `quickly`,
    /// long work, and work of a kind that was slow a short while ago. `work` may be called twice.
    fn answer<T>(
        self: &Arc<Self>,
        kind: Kind,
        bytes: usize,
        work: impl Fn(&Engine) -> io::Result<T> + Send + 'static,
        reply: impl FnOnce(io::Result<T>) + Send + 'static,
    ) {
        self.pace.arrived();
        let slow = self.slow.get(kind as usize);
        if let Some(slow) = slow
            && !slow.is_slow()
        {
            let start = Instant::now();
            let result = quickly(|| work(&self.engine));
            if !would_wait(&result) {
                slow.took(start.elapsed(), kind.expected(bytes));
                reply(result);
                self.count[0].fetch_add(1, Ordering::Relaxed);
                return self.pace.answered(bytes);
            }
        }
        self.count[1].fetch_add(1, Ordering::Relaxed);
        let shared = self.clone();
        self.engine.helpers().run(move || {
            let start = Instant::now();
            let result = work(&shared.engine);
            if let Some(slow) = shared.slow.get(kind as usize) {
                slow.took(start.elapsed(), kind.expected(bytes));
            }
            reply(result);
            shared.pace.answered(bytes);
        });
        self.pace.answered(bytes);
    }

    /// Hands a file that was just opened to the kernel, if that is possible.
    fn direct(&self, file: &File) -> Option<Direct> {
        if !self.direct.load(Ordering::Relaxed) {
            return None;
        }
        let meta = Meta::of(file).ok()?;
        // Only root and the owner can find out whether it is still used, see below
        let unsuitable = self.user != 0 && meta.uid != self.user;
        // The kernel does not tell us when somebody writes, so we could not take the rights of a
        // program away. The filesystem below does it, see `direct`, but better ask us each time.
        if unsuitable || gives_rights(&meta) {
            return None;
        }
        // A program can close a file and still have it mapped into memory. We hear nothing of that
        // if the kernel uses the file itself, so the filesystem below must be able to tell.
        let direct = if *self.can_tell_use.get_or_init(|| can_tell_use(file)) {
            DirectFile::new(&self.link.get()?.device, file)
        } else {
            Err(io::ErrorKind::Unsupported.into())
        };
        match direct {
            Ok(file) => Some(Arc::new(file)),
            Err(error) => {
                log::info!("the kernel cannot use the files itself: {error}");
                self.direct.store(false, Ordering::Relaxed);
                None
            }
        }
    }

    /// How long the kernel may remember what it is told about a file
    fn ttl(&self, meta: &Meta) -> Duration {
        if gives_rights(meta) {
            // When somebody writes, these rights are taken away below. The kernel is not told, or a
            // moment too late, and would still start the program with them.
            return Duration::ZERO;
        }
        // Writing into mapped memory changes the time without the kernel or us noticing
        let is_old = || SystemTime::now().duration_since(system_time(meta.mtime)).is_ok_and(|age| age > self.ttl);
        if self.direct.load(Ordering::Relaxed) && meta.is_file() && !is_old() { TTL_SHORT } else { self.ttl }
    }

    fn open_flags(&self, opened: &Opened) -> FopenFlags {
        let mut flags = FopenFlags::empty();
        if opened.direct.is_none() {
            // The kernel still drops its copy if size or time are not as before
            flags |= FopenFlags::FOPEN_KEEP_CACHE;
        }
        if self.write_cache && !opened.readable {
            // The kernel would read what is around the data that a program writes
            flags |= FopenFlags::FOPEN_DIRECT_IO;
        }
        if !self.flush {
            flags |= FopenFlags::FOPEN_NOFLUSH;
        }
        flags
    }

    fn reply_entry(&self, reply: ReplyEntry, result: io::Result<(u64, Meta)>) {
        match result {
            // Numbers are never used again, so the generation is always the same
            Ok((ino, meta)) => reply.entry(&self.ttl(&meta), &attr(ino, &meta), Generation(0)),
            Err(error) => reply.error(code(error)),
        }
    }

    fn reply_attr(&self, reply: ReplyAttr, ino: u64, result: io::Result<Meta>) {
        match result {
            Ok(meta) => reply.attr(&self.ttl(&meta), &attr(ino, &meta)),
            Err(error) => reply.error(code(error)),
        }
    }

    /// What a folder contained when the program began to read it
    fn folder(&self, engine: &Engine, ino: u64, handle: u64, from_start: bool) -> io::Result<Arc<Vec<Entry>>> {
        // From the start means that the program wants to see changes
        if !from_start && let Some(entries) = self.folders.lock().unwrap().get(&handle) {
            return Ok(entries.clone());
        }
        let entries = Arc::new(engine.entries(ino)?);
        self.folders.lock().unwrap().insert(handle, entries.clone());
        Ok(entries)
    }
}

/// The entry at a place in a folder. The first two are `.` and `..`.
fn place(entries: &[Entry], at: u64) -> Option<&Entry> {
    entries.get(usize::try_from(at).ok()?.checked_sub(2)?)
}

fn would_wait<T>(result: &io::Result<T>) -> bool {
    result.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

fn is_missing<T>(result: &io::Result<T>) -> bool {
    result.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

/// Whether a program in this file runs with the rights of its owner or group
fn gives_rights(meta: &Meta) -> bool {
    meta.is_file() && meta.mode & 0o6000 != 0
}

fn direct_id(direct: &Direct) -> u32 {
    direct.downcast_ref::<DirectFile>().expect("only we make these").id()
}

fn by_root(req: &Request) -> bool {
    req.uid() == Some(0)
}

impl Filesystem for Squeeze {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Works without them too
        let mut wish = |capability| config.add_capabilities(capability).is_ok();
        wish(InitFlags::FUSE_PARALLEL_DIROPS);
        wish(InitFlags::FUSE_CACHE_SYMLINKS);
        // We take the rights of a program away when somebody writes to it or empties it, so the kernel
        // need not ask about them before each write. But then it does not know that they are gone, and
        // could start the program with them just after a write. So it does all that itself where these
        // rights count, which they usually do not.
        if !self.0.suid {
            wish(InitFlags::FUSE_HANDLE_KILLPRIV_V2);
            wish(InitFlags::FUSE_ATOMIC_O_TRUNC);
        }
        if wish(InitFlags::FUSE_DO_READDIRPLUS) {
            wish(InitFlags::FUSE_READDIRPLUS_AUTO);
        }
        // Over another layer we could not find out whether a file is still mapped into memory
        let direct = self.0.direct.load(Ordering::Relaxed) && !self.0.engine.lower().is_layer();
        // The kernel can do only one of these
        let direct = direct && wish(InitFlags::FUSE_PASSTHROUGH);
        if !direct && self.0.write_cache {
            wish(InitFlags::FUSE_WRITEBACK_CACHE);
        }
        self.0.direct.store(direct, Ordering::Relaxed);
        if direct {
            let _ = config.set_max_stack_depth(1);
        }
        Ok(())
    }

    fn destroy(&self) {
        self.0.engine.helpers().finish();
        self.0.engine.save_all_lists();
        let [quick, slow] = &self.0.count;
        log::debug!("answered {quick:?} requests at once, {slow:?} with helpers");
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (shared, name) = (self.0.clone(), name.to_owned());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.lookup(parent.0, &name),
            move |result| {
                if shared.remember_missing && is_missing(&result) {
                    let nothing = Meta::nothing();
                    return reply.entry(&shared.ttl, &attr(0, &nothing), Generation(0));
                }
                shared.reply_entry(reply, result);
            },
        );
    }

    fn forget(&self, _req: &Request, ino: INodeNo, lookups: u64) {
        self.0.engine.forget(ino.0, lookups);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let shared = self.0.clone();
        let reply = move |result| shared.reply_attr(reply, ino.0, result);
        self.0.answer(Kind::Metadata, 0, move |engine| engine.stat(ino.0), reply);
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _fh: Option<FileHandle>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let drop_rights = kill_suid_gid && self.0.user == 0;
        let change = move |engine: &Engine| {
            if let Some(size) = changes.size {
                engine.truncate(ino.0, size)?;
                if drop_rights {
                    engine.drop_rights(ino.0)?;
                }
            }
            if changes.uid.is_some() || changes.gid.is_some() {
                engine.set_owner(ino.0, changes.uid, changes.gid)?;
            }
            // After the owner, because changing that clears some bits
            if let Some(mode) = changes.mode {
                engine.set_mode(ino.0, mode.bits().into())?;
            }
            if changes.atime.is_some() || changes.mtime.is_some() {
                let times = rfs::Timestamps {
                    last_access: timespec(changes.atime),
                    last_modification: timespec(changes.mtime),
                };
                engine.set_times(ino.0, &times)?;
            }
            engine.stat(ino.0)
        };
        let shared = self.0.clone();
        self.0.answer(Kind::Metadata, 0, change, move |result| shared.reply_attr(reply, ino.0, result));
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.read_link(ino.0),
            move |result| match result {
                Ok(target) => reply.data(&target),
                Err(error) => reply.error(code(error)),
            },
        );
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
        let (shared, name, mode) = (self.0.clone(), name.to_owned(), mode.bits().into());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.make_node(parent.0, &name, kind, mode, rdev.into(), owner(by)),
            move |result| shared.reply_entry(reply, result),
        );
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
        let (shared, name, mode) = (self.0.clone(), name.to_owned(), mode.bits().into());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.make_dir(parent.0, &name, mode, owner(by)),
            move |result| shared.reply_entry(reply, result),
        );
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        let work = move |engine: &Engine| engine.unlink(parent.0, &name);
        self.0.answer(Kind::Metadata, 0, work, move |result| answer(reply, result));
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        let work = move |engine: &Engine| engine.remove_dir(parent.0, &name);
        self.0.answer(Kind::Metadata, 0, work, move |result| answer(reply, result));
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
        let (shared, name, target) = (self.0.clone(), name.to_owned(), target.to_owned());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.make_symlink(parent.0, &name, &target, owner(by)),
            move |result| shared.reply_entry(reply, result),
        );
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
        let (name, new_name) = (name.to_owned(), new_name.to_owned());
        let work = move |engine: &Engine| engine.rename(parent.0, &name, new_parent.0, &new_name, flags);
        self.0.answer(Kind::Metadata, 0, work, move |result| answer(reply, result));
    }

    fn link(&self, _req: &Request, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (shared, name) = (self.0.clone(), name.to_owned());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.link(ino.0, parent.0, &name),
            move |result| shared.reply_entry(reply, result),
        );
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, kill_suid_gid: bool, reply: ReplyOpen) {
        let drop_rights = kill_suid_gid && self.0.user == 0;
        let (shared, by) = (self.0.clone(), self.0.clone());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| {
                if drop_rights {
                    engine.drop_rights(ino.0)?;
                }
                let truncate = flags.0 & libc::O_TRUNC != 0;
                engine.open_with(ino.0, writes(flags), truncate, &|file| by.direct(file))
            },
            move |result| match result {
                Ok(opened) => {
                    let flags = shared.open_flags(&opened);
                    match &opened.direct {
                        Some(direct) => {
                            // SAFETY: the number belongs to this session and is not closed here
                            let backing = unsafe { reply.wrap_backing(direct_id(direct)) };
                            reply.opened_passthrough(FILE, flags, &backing);
                            let _ = backing.into_raw();
                        }
                        None => reply.opened(FILE, flags),
                    }
                }
                Err(error) => reply.error(code(error)),
            },
        );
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
        let (shared, name, helper) = (self.0.clone(), name.to_owned(), self.0.clone());
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.create_with(parent.0, &name, how, owner(by), &|file| helper.direct(file)),
            move |result| match result {
                Ok((ino, meta, opened)) => {
                    let (flags, ttl, attr) = (shared.open_flags(&opened), shared.ttl(&meta), attr(ino, &meta));
                    match &opened.direct {
                        Some(direct) => {
                            // SAFETY: the number belongs to this session and is not closed here
                            let backing = unsafe { reply.wrap_backing(direct_id(direct)) };
                            reply.created_passthrough(&ttl, &attr, Generation(0), FILE, flags, &backing);
                            let _ = backing.into_raw();
                        }
                        None => reply.created(&ttl, &attr, Generation(0), FILE, flags),
                    }
                }
                Err(error) => reply.error(code(error)),
            },
        );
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
        let size = size as usize;
        // The result stays in the buffer of the thread that did the work
        self.0.answer(
            Kind::Read,
            size,
            move |engine| {
                BUFFER.with_borrow_mut(|buf| {
                    if buf.len() < size {
                        buf.resize(size, 0);
                    }
                    engine.read(ino.0, &mut buf[..size], offset)
                })
            },
            move |result| match result {
                Ok(n) => BUFFER.with_borrow(|buf| reply.data(&buf[..n])),
                Err(error) => reply.error(code(error)),
            },
        );
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let drop_rights = self.0.user == 0 && write_flags.contains(WriteFlags::FUSE_WRITE_KILL_SUIDGID);
        let write = move |engine: &Engine, data: &[u8]| {
            if drop_rights {
                engine.drop_rights(ino.0)?;
            }
            engine.write(ino.0, data, offset)
        };
        let (kind, bytes) = (Kind::Write, data.len());
        let reply = move |result| match result {
            Ok(()) => reply.written(bytes as u32),
            Err(error) => reply.error(code(error)),
        };
        // Like `answer`, but the data is copied only if a helper does it
        let slow = &self.0.slow[kind as usize];
        if !slow.is_slow() {
            self.0.pace.arrived();
            let start = Instant::now();
            let result = quickly(|| write(&self.0.engine, data));
            if !would_wait(&result) {
                slow.took(start.elapsed(), kind.expected(bytes));
                reply(result);
                self.0.count[0].fetch_add(1, Ordering::Relaxed);
                return self.0.pace.answered(bytes);
            }
        }
        let data = data.to_vec();
        self.0.answer(kind, bytes, move |engine| write(engine, &data), reply);
    }

    fn flush(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        // Comes only if closing can fail, and then it also takes long
        self.0.answer(Kind::Long, 0, move |engine| engine.flush(ino.0), move |result| answer(reply, result));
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
        let work = move |engine: &Engine| engine.close(ino.0, writes(flags));
        let shared = self.0.clone();
        self.0.answer(Kind::Metadata, 0, work, move |_| {
            reply.ok();
            if writes(flags)
                && shared.direct.load(Ordering::Relaxed)
                && let Some(link) = shared.link.get()
            {
                // What was written through mapped memory changed the time without the kernel noticing
                let _ = link.notifier.inval_inode(ino, -1, 0);
            }
        });
    }

    fn fsync(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, datasync: bool, reply: ReplyEmpty) {
        self.0.answer(Kind::Long, 0, move |engine| engine.sync(ino.0, datasync), move |result| answer(reply, result));
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let handle = self.0.next_folder.fetch_add(1, Ordering::Relaxed);
        // The kernel drops its copy when it changes something in the folder
        reply.opened(FileHandle(handle), FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let shared = self.0.clone();
        self.0.answer(
            Kind::Folder,
            reply.remaining_capacity(),
            move |engine| Ok((shared.folder(engine, ino.0, fh.0, offset == 0)?, engine.parent(ino.0))),
            move |result| {
                let (entries, parent) = match result {
                    Ok(found) => found,
                    Err(error) => return reply.error(code(error)),
                };
                for at in offset.. {
                    let full = match at {
                        0 => reply.add(ino, 1, FileType::Directory, "."),
                        1 => reply.add(INodeNo(parent), 2, FileType::Directory, ".."),
                        _ => match place(&entries, at) {
                            Some((ino, of, name)) => {
                                reply.add(ino.map_or(UNKNOWN_INO, INodeNo), at + 1, kind(*of), name)
                            }
                            None => break,
                        },
                    };
                    if full {
                        break;
                    }
                }
                reply.ok();
            },
        );
    }

    fn readdirplus(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        /// What an entry takes besides its name
        const ENTRY: usize = 152;
        let (shared, after) = (self.0.clone(), self.0.clone());
        let room = reply.remaining_capacity();
        self.0.answer(
            Kind::Folder,
            room,
            move |engine| {
                let entries = shared.folder(engine, ino.0, fh.0, offset == 0)?;
                // As many as there is room for. One that cannot be looked up is listed all the same.
                let (mut found, mut left) = (Vec::new(), room);
                for at in offset.max(2).. {
                    let Some((_, _, name)) = place(&entries, at) else { break };
                    let Some(rest) = left.checked_sub(ENTRY + name.len()) else { break };
                    left = rest;
                    found.push(engine.lookup(ino.0, name).ok());
                }
                Ok((entries, engine.parent(ino.0), found))
            },
            move |result| {
                let (entries, parent, found) = match result {
                    Ok(found) => found,
                    Err(error) => return reply.error(code(error)),
                };
                let mut full = false;
                for (at, ino) in [(0, ino), (1, INodeNo(parent))] {
                    if offset <= at && !full {
                        let name = if at == 0 { "." } else { ".." };
                        full = reply.add_without_attr(ino, at + 1, FileType::Directory, name);
                    }
                }
                for (at, found) in (offset.max(2)..).zip(found) {
                    let Some((_, of, name)) = place(&entries, at) else { break };
                    match found {
                        Some((ino, meta)) => {
                            let (ttl, attr) = (after.ttl(&meta), attr(ino, &meta));
                            full = full || reply.add(at + 1, name, &ttl, &attr, Generation(0));
                            if full {
                                // The kernel never hears of it
                                after.engine.forget(ino, 1);
                            }
                        }
                        None => full = full || reply.add_without_attr(UNKNOWN_INO, at + 1, kind(*of), name),
                    }
                }
                reply.ok();
            },
        );
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.0.folders.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn fsyncdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        self.0.answer(Kind::Long, 0, move |engine| engine.sync_folder(ino.0), move |result| answer(reply, result));
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        self.0.answer(
            Kind::Metadata,
            0,
            |engine| Ok(rfs::fstatvfs(engine.lower().root())?),
            move |result| match result {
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
                Err(error) => reply.error(code(error)),
            },
        );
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
            let work = move |engine: &Engine| {
                match engine.compress(ino.0, &mut || !engine.queue().stopped())? {
                    Outcome::InUse | Outcome::Changed => Err(rustix::io::Errno::BUSY.into()),
                    _ => Ok(()),
                }
            };
            return self.0.answer(Kind::Long, 0, work, move |result| answer(reply, result));
        }
        if text.starts_with(OURS) {
            return reply.error(Errno::EPERM);
        }
        if text.starts_with("system.posix_acl_") {
            // The kernel would not check them on this mount
            return reply.error(Errno::EOPNOTSUPP);
        }
        let (name, value) = (name.to_owned(), value.to_vec());
        let work = move |engine: &Engine| engine.set_xattr(ino.0, &name, &value, flags.bits() as u32);
        self.0.answer(Kind::Metadata, 0, work, move |result| answer(reply, result));
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let name = name.to_owned();
        let work = move |engine: &Engine| {
            if name == STORED {
                let size = engine.stored_size(ino.0)?.ok_or(rustix::io::Errno::NODATA)?;
                Ok(size.to_string().into_bytes())
            } else if name == QUEUE {
                Ok(engine.waiting().to_string().into_bytes())
            } else {
                engine.get_xattr(ino.0, &name)
            }
        };
        self.0.answer(Kind::Metadata, 0, work, move |result| answer_xattr(reply, size, result));
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let work = move |engine: &Engine| engine.list_xattrs(ino.0);
        self.0.answer(Kind::Metadata, 0, work, move |result| answer_xattr(reply, size, result));
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        let work = move |engine: &Engine| engine.remove_xattr(ino.0, &name);
        self.0.answer(Kind::Metadata, 0, work, move |result| answer(reply, result));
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
        req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: FallocateFlags,
        reply: ReplyEmpty,
    ) {
        let mode = rfs::FallocateFlags::from_bits_retain(mode.bits() as u32);
        let drop_rights = self.0.user == 0 && !by_root(req);
        let work = move |engine: &Engine| {
            engine.allocate(ino.0, offset, length, mode)?;
            if drop_rights { engine.drop_rights(ino.0) } else { Ok(()) }
        };
        self.0.answer(Kind::Long, 0, work, move |result| answer(reply, result));
    }

    fn copy_file_range(
        &self,
        req: &Request,
        from: INodeNo,
        _from_handle: FileHandle,
        from_at: u64,
        to: INodeNo,
        _to_handle: FileHandle,
        to_at: u64,
        len: u64,
        _flags: CopyFileRangeFlags,
        reply: ReplyCopyFileRange,
    ) {
        let drop_rights = self.0.user == 0 && !by_root(req);
        let work = move |engine: &Engine| {
            if drop_rights {
                engine.drop_rights(to.0)?;
            }
            engine.copy(from.0, from_at, to.0, to_at, len)
        };
        self.0.answer(Kind::Long, 0, work, move |result| match result {
            Ok(copied) => reply.copied(copied),
            Err(error) => reply.error(code(error)),
        });
    }

    fn lseek(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, whence: Whence, reply: ReplyLseek) {
        self.0.answer(
            Kind::Metadata,
            0,
            move |engine| engine.seek(ino.0, offset, whence == Whence::Data),
            move |result| match result {
                Ok(offset) => reply.offset(offset),
                Err(error) => reply.error(code(error)),
            },
        );
    }
}
