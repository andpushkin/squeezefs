//! System calls on the source directory. All paths are relative to it.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rustix::fs::{self, AtFlags, Dir, FileType, FlockOperation, IFlags, Mode, OFlags, XattrFlags};
use rustix::io::Errno;

/// Seconds and nanoseconds since 1970
pub type Time = (i64, u32);

/// The folder with our lists and temporary files in each folder
pub const HIDDEN: &str = ".squzefs";
const TEMP: &str = "tmp-";
/// The content of a file that is being overwritten, or could not be. Is not removed as a leftover.
const SAVED: &str = "saved-";
/// What `statfs` says of a FUSE filesystem
const FUSE: u32 = 0x6573_5546;

/// What `stat` says, with the same types on all processors
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub size: u64,
    pub blocks: u64,
    pub blksize: u32,
    pub atime: Time,
    pub mtime: Time,
    pub ctime: Time,
}

/// Changes whenever a file changes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    pub size: u64,
    mtime: Time,
    ctime: Time,
}

impl Meta {
    #[allow(clippy::unnecessary_cast)] // The types differ between processors
    fn new(s: fs::Stat) -> Meta {
        Meta {
            dev: s.st_dev as u64,
            ino: s.st_ino as u64,
            mode: s.st_mode as u32,
            nlink: s.st_nlink as u32,
            uid: s.st_uid,
            gid: s.st_gid,
            rdev: s.st_rdev as u32,
            size: s.st_size as u64,
            blocks: s.st_blocks as u64,
            blksize: s.st_blksize as u32,
            atime: (s.st_atime as i64, s.st_atime_nsec as u32),
            mtime: (s.st_mtime as i64, s.st_mtime_nsec as u32),
            ctime: (s.st_ctime as i64, s.st_ctime_nsec as u32),
        }
    }

    /// Of a file that does not exist
    pub fn nothing() -> Meta {
        Meta {
            dev: 0,
            ino: 0,
            mode: FileType::RegularFile.as_raw_mode(),
            nlink: 0,
            uid: 0,
            gid: 0,
            rdev: 0,
            size: 0,
            blocks: 0,
            blksize: 0,
            atime: (0, 0),
            mtime: (0, 0),
            ctime: (0, 0),
        }
    }

    pub fn of(file: impl AsFd) -> io::Result<Meta> {
        Ok(Meta::new(fs::fstat(file)?))
    }

    pub fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.mode)
    }

    pub fn is_file(&self) -> bool {
        self.kind() == FileType::RegularFile
    }

    pub fn is_dir(&self) -> bool {
        self.kind() == FileType::Directory
    }

    pub fn stamp(&self) -> Stamp {
        Stamp { dev: self.dev, ino: self.ino, size: self.size, mtime: self.mtime, ctime: self.ctime }
    }
}

fn timespec(time: Time) -> fs::Timespec {
    fs::Timespec { tv_sec: time.0, tv_nsec: time.1 as _ }
}

pub struct Lower {
    root: OwnedFd,
    /// Marks the temporary files of this process
    run: String,
    temps: AtomicU64,
    case_insensitive: bool,
}

/// A temporary file in the hidden folder of a folder
pub struct Temp<'a> {
    pub file: File,
    lower: &'a Lower,
    path: PathBuf,
    stays: bool,
}

impl Temp<'_> {
    /// Does not remove it, returns where it is.
    pub fn leave(mut self) -> PathBuf {
        self.stays = true;
        self.path.clone()
    }
}

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        if !self.stays {
            let _ = fs::unlinkat(&self.lower.root, &self.path, AtFlags::empty());
        }
    }
}

impl Lower {
    pub fn open(source: &Path) -> io::Result<Lower> {
        let root = fs::open(source, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        match fs::flock(&root, FlockOperation::NonBlockingLockExclusive) {
            Err(Errno::WOULDBLOCK) => {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    format!("{} is already in use by another squeezefs", source.display()),
                ));
            }
            // Some network filesystems cannot lock directories
            Err(error) => log::warn!("cannot lock {}: {error}", source.display()),
            Ok(()) => {}
        }
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        let mut lower = Lower {
            root,
            run: format!("{}-{:x}-", std::process::id(), now.as_nanos()),
            temps: AtomicU64::new(0),
            case_insensitive: false,
        };
        lower.case_insensitive = lower.probe_case();
        Ok(lower)
    }

    fn probe_case(&self) -> bool {
        let here = Path::new(".");
        let existed = self.stat(Path::new(HIDDEN)).is_ok();
        if self.hidden_dir(here).is_err() {
            return false;
        }
        let found = self.stat(Path::new(&HIDDEN.to_uppercase())).is_ok();
        if !existed {
            self.remove_hidden(here, false);
        }
        found
    }

    pub fn root(&self) -> BorrowedFd<'_> {
        self.root.as_fd()
    }

    /// Whether `a` and `A` are the same file
    pub fn case_insensitive(&self) -> bool {
        self.case_insensitive
    }

    fn is_one_of(&self, kinds: &[u32]) -> bool {
        // The type of the number differs between processors
        fs::fstatfs(&self.root).is_ok_and(|s| kinds.contains(&(s.f_type as u32)))
    }

    /// Filesystems that write data to a server when a file is closed, and can fail then
    pub fn closing_can_fail(&self) -> bool {
        const NFS: u32 = 0x6969;
        const SMB: u32 = 0x517b;
        const SMB2: u32 = 0xfe53_4d42;
        const CIFS: u32 = 0xff53_4d42;
        const CEPH: u32 = 0x00c3_6400;
        const AFS: u32 = 0x5346_414f;
        const V9FS: u32 = 0x0102_1997;
        self.is_one_of(&[NFS, SMB, SMB2, CIFS, CEPH, AFS, V9FS, FUSE])
    }

    /// Whether the filesystem is itself a layer over another one
    pub fn is_layer(&self) -> bool {
        const OVERLAY: u32 = 0x794c_7630;
        const ECRYPTFS: u32 = 0xf15f;
        self.is_one_of(&[OVERLAY, ECRYPTFS, FUSE])
    }

    pub fn is_hidden(&self, name: &OsStr) -> bool {
        name == HIDDEN || self.case_insensitive && name.eq_ignore_ascii_case(HIDDEN)
    }

    pub fn stat(&self, path: &Path) -> io::Result<Meta> {
        Ok(Meta::new(fs::statat(&self.root, path, AtFlags::SYMLINK_NOFOLLOW)?))
    }

    pub fn open_file(&self, path: &Path, flags: OFlags) -> io::Result<File> {
        let flags = flags | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        Ok(fs::openat(&self.root, path, flags, Mode::empty())?.into())
    }

    /// The names in a folder with their types, without `.` and `..`
    pub fn list(&self, folder: &Path) -> io::Result<Vec<(OsString, FileType)>> {
        let mut names = Vec::new();
        for entry in Dir::new(self.open_file(folder, OFlags::RDONLY | OFlags::DIRECTORY)?)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push((OsString::from_vec(name.to_vec()), entry.file_type()));
            }
        }
        Ok(names)
    }

    fn keep_times<T>(&self, folder: &Path, change: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let before = self.stat(folder)?;
        let result = change()?;
        let times = fs::Timestamps {
            last_access: timespec(before.atime),
            last_modification: timespec(before.mtime),
        };
        // Only the owner may do this. The content is right without it.
        let _ = fs::utimensat(&self.root, folder, &times, AtFlags::SYMLINK_NOFOLLOW);
        Ok(result)
    }

    /// Creates the hidden folder of a folder if needed.
    pub fn hidden_dir(&self, folder: &Path) -> io::Result<()> {
        let path = folder.join(HIDDEN);
        if self.stat(&path).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        self.keep_times(folder, || Ok(fs::mkdirat(&self.root, &path, Mode::RWXU)?))
    }

    /// A new file in the hidden folder of a folder, which must exist
    pub fn temp(&self, folder: &Path) -> io::Result<Temp<'_>> {
        let number = self.temps.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(HIDDEN).join(format!("{TEMP}{}{number}", self.run));
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let file = fs::openat(&self.root, &path, flags, Mode::RUSR | Mode::WUSR)?.into();
        Ok(Temp { file, lower: self, path, stays: false })
    }

    /// Gives a temporary file a name that stays after a crash, durably. `name` is the file that it
    /// is for.
    pub fn save(&self, temp: &mut Temp, name: &OsStr) -> io::Result<()> {
        // A name can have 255 bytes
        let name = name.to_string_lossy();
        let end = (0..=150).rev().find(|end| name.is_char_boundary(*end)).unwrap_or(0);
        let number = self.temps.fetch_add(1, Ordering::Relaxed);
        let hidden = parent(&temp.path);
        let path = hidden.join(format!("{SAVED}{}{number}-{}", self.run, &name[..end]));
        temp.file.sync_all()?;
        fs::renameat(&self.root, &temp.path, &self.root, &path)?;
        temp.path = path;
        self.sync_folder(parent(&temp.path))
    }

    /// Puts a temporary file in the place of another file. The folder keeps its times.
    pub fn swap_in(&self, temp: &mut Temp, path: &Path) -> io::Result<()> {
        self.keep_times(parent(path), || Ok(fs::renameat(&self.root, &temp.path, &self.root, path)?))?;
        temp.stays = true;
        Ok(())
    }

    /// Makes changes of names in a folder durable.
    pub fn sync_folder(&self, folder: &Path) -> io::Result<()> {
        match fs::fsync(self.open_file(folder, OFlags::RDONLY | OFlags::DIRECTORY)?) {
            // Not every filesystem can sync a folder
            Err(Errno::INVAL | Errno::OPNOTSUPP) => Ok(()),
            result => Ok(result?),
        }
    }

    /// Removes temporary files that earlier runs left behind.
    pub fn clean_hidden(&self, folder: &Path) {
        let hidden = folder.join(HIDDEN);
        for (name, _) in self.list(&hidden).unwrap_or_default() {
            let is_old = |kind: &str| {
                let rest = name.as_bytes().strip_prefix(kind.as_bytes());
                rest.is_some_and(|rest| !rest.starts_with(self.run.as_bytes()))
            };
            if is_old(TEMP) {
                let _ = fs::unlinkat(&self.root, hidden.join(&name), AtFlags::empty());
            } else if is_old(SAVED) {
                log::warn!(
                    "a file was not completely overwritten. If it is damaged, its content is in {}, otherwise delete that",
                    hidden.join(&name).display()
                );
            }
        }
    }

    /// Whether there is anything in the folder that is not a folder
    pub fn has_files(&self, folder: &Path) -> bool {
        self.list(folder).is_ok_and(|names| names.iter().any(|(_, kind)| *kind != FileType::Directory))
    }

    pub fn remove_if_exists(&self, path: &Path) -> io::Result<()> {
        match fs::unlinkat(&self.root, path, AtFlags::empty()) {
            Err(Errno::NOENT) => Ok(()),
            result => Ok(result?),
        }
    }

    /// Removes the hidden folder and everything in it. If there is saved content of a file, that
    /// stays, unless `also_saved`.
    pub fn remove_hidden(&self, folder: &Path, also_saved: bool) {
        let hidden = folder.join(HIDDEN);
        let Ok(names) = self.list(&hidden) else { return };
        for (name, _) in names {
            if also_saved || !name.as_bytes().starts_with(SAVED.as_bytes()) {
                let _ = fs::unlinkat(&self.root, hidden.join(name), AtFlags::empty());
            }
        }
        let _ = self.keep_times(folder, || Ok(fs::unlinkat(&self.root, &hidden, AtFlags::REMOVEDIR)?));
    }

    /// Removes the given lists, and the hidden folder if nothing else is in it. Returns whether
    /// that is gone too.
    pub fn remove_lists(&self, folder: &Path, lists: &[&str]) -> bool {
        let hidden = folder.join(HIDDEN);
        for list in lists {
            let _ = fs::unlinkat(&self.root, hidden.join(list), AtFlags::empty());
        }
        let _ = self.keep_times(folder, || Ok(fs::unlinkat(&self.root, &hidden, AtFlags::REMOVEDIR)?));
        self.stat(&hidden).is_err()
    }

    /// Before a folder is removed: it counts as empty if only the hidden folder is left.
    /// Returns whether it is empty now.
    pub fn remove_hidden_if_alone(&self, folder: &Path) -> io::Result<bool> {
        let alone = self.list(folder)?.iter().all(|(name, _)| self.is_hidden(name));
        if alone {
            self.remove_hidden(folder, true);
        }
        Ok(alone)
    }

    // Extended attributes have no calls relative to a directory, /proc leads there

    fn proc_path(&self, path: &Path) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.root.as_raw_fd())).join(path)
    }

    pub fn get_xattr(&self, path: &Path, name: &OsStr) -> io::Result<Vec<u8>> {
        let path = self.proc_path(path);
        with_growing_buffer(|buf| fs::lgetxattr(&path, name, buf))
    }

    pub fn list_xattrs(&self, path: &Path) -> io::Result<Vec<u8>> {
        let path = self.proc_path(path);
        with_growing_buffer(|buf| fs::llistxattr(&path, buf))
    }

    pub fn set_xattr(&self, path: &Path, name: &OsStr, value: &[u8], flags: u32) -> io::Result<()> {
        let flags = XattrFlags::from_bits_retain(flags);
        Ok(fs::lsetxattr(self.proc_path(path), name, value, flags)?)
    }

    pub fn remove_xattr(&self, path: &Path, name: &OsStr) -> io::Result<()> {
        Ok(fs::lremovexattr(self.proc_path(path), name)?)
    }
}

/// The folder of a relative path
pub fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent != Path::new("") => parent,
        _ => Path::new("."),
    }
}

fn with_growing_buffer(mut read: impl FnMut(&mut [u8]) -> rustix::io::Result<usize>) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; 1024];
    loop {
        match read(&mut buf) {
            Ok(len) => {
                buf.truncate(len);
                return Ok(buf);
            }
            // 64 KiB is the largest the kernel allows
            Err(Errno::RANGE) if buf.len() < 65536 => buf.resize(buf.len() * 8, 0),
            Err(error) => return Err(error.into()),
        }
    }
}

fn xattrs(file: &File) -> io::Result<Vec<(OsString, Vec<u8>)>> {
    let names = match with_growing_buffer(|buf| fs::flistxattr(file, buf)) {
        Ok(names) => names,
        Err(error) if Errno::from_io_error(&error) == Some(Errno::OPNOTSUPP) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let name = OsStr::from_bytes(name);
            let value = with_growing_buffer(|buf| fs::fgetxattr(file, name, buf))?;
            Ok((name.to_owned(), value))
        })
        .collect()
}

/// Copies owner, attributes, permissions and times. Fails if one of them cannot be kept.
pub fn copy_metadata(from: &File, to: &File) -> io::Result<()> {
    let (want, have) = (Meta::of(from)?, Meta::of(to)?);
    if (want.uid, want.gid) != (have.uid, have.gid) {
        fs::fchown(to, Some(fs::Uid::from_raw(want.uid)), Some(fs::Gid::from_raw(want.gid)))?;
    }
    let (wanted, existing) = (xattrs(from)?, xattrs(to)?);
    for (name, _) in &existing {
        if !wanted.iter().any(|(wanted, _)| wanted == name) {
            fs::fremovexattr(to, name.as_os_str())?;
        }
    }
    for entry in wanted.iter().filter(|entry| !existing.contains(entry)) {
        let (name, value) = entry;
        if name == "security.ima" || name == "security.evm" {
            // A signature of the content, it would be wrong for the compressed file
            return Err(io::ErrorKind::Unsupported.into());
        }
        fs::fsetxattr(to, name.as_os_str(), value, XattrFlags::empty())?;
    }
    if want.mode != Meta::of(to)?.mode {
        fs::fchmod(to, Mode::from_raw_mode(want.mode & 0o7777))?;
    }
    let times =
        fs::Timestamps { last_access: timespec(want.atime), last_modification: timespec(want.mtime) };
    Ok(fs::futimens(to, &times)?)
}

/// Keeps everybody else from opening a file (a lease). They wait until it is dropped, so that
/// must happen soon.
pub struct Claim<'a>(Option<&'a File>);

impl Claim<'_> {
    /// None if somebody has the file open or mapped, here or in another process.
    ///
    /// If that cannot be found out, nobody has.
    pub fn new(file: &File) -> Option<Claim<'_>> {
        match set_lease(file, libc::F_WRLCK) {
            Ok(()) => Some(Claim(Some(file))),
            Err(Errno::AGAIN) => None,
            Err(_) => Some(Claim(None)),
        }
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.0 {
            let _ = set_lease(file, libc::F_UNLCK);
        }
    }
}

/// Whether `Claim` can find out who uses a file on this filesystem
pub fn can_tell_use(file: &File) -> bool {
    match set_lease(file, libc::F_WRLCK) {
        Ok(()) => set_lease(file, libc::F_UNLCK).is_ok(),
        Err(error) => error == Errno::AGAIN,
    }
}

fn set_lease(file: &File, kind: libc::c_int) -> Result<(), Errno> {
    /// Which signal tells us that somebody waits. The usual one would end the process.
    const F_SETSIG: libc::c_int = 10;
    let call = |command, value: libc::c_int| {
        // SAFETY: both commands take a number
        match unsafe { libc::fcntl(file.as_raw_fd(), command, value) } {
            -1 => Err(Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::IO)),
            _ => Ok(()),
        }
    };
    // Ignored if nobody asks for it
    call(F_SETSIG, libc::SIGURG)?;
    call(libc::F_SETLEASE, kind)
}

/// Whether the file has no flags that a copy would lose or that forbid replacing it
pub fn can_be_replaced(file: &File) -> bool {
    let keep = IFlags::IMMUTABLE | IFlags::APPEND | IFlags::NOCOW;
    // Most filesystems have no flags at all
    fs::ioctl_getflags(file).map_or(true, |flags| !flags.intersects(keep))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::{Duration, SystemTime};

    fn old() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
    }

    fn age(path: &Path) {
        File::open(path).unwrap().set_modified(old()).unwrap();
    }

    #[test]
    fn swap_keeps_parent_times() {
        let dir = test_dir();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("file"), "before").unwrap();
        age(&sub);
        let lower = Lower::open(dir.path()).unwrap();
        lower.hidden_dir(Path::new("sub")).unwrap();
        let mut temp = lower.temp(Path::new("sub")).unwrap();
        (&temp.file).write_all(b"after").unwrap();
        assert_eq!(fs::read(sub.join("file")).unwrap(), b"before");
        lower.swap_in(&mut temp, Path::new("sub/file")).unwrap();
        assert_eq!(fs::read(sub.join("file")).unwrap(), b"after");
        assert_eq!(fs::metadata(&sub).unwrap().modified().unwrap(), old());
        assert_eq!(fs::read_dir(sub.join(HIDDEN)).unwrap().count(), 0);
    }

    #[test]
    fn dropped_temp_file_disappears() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        lower.hidden_dir(Path::new(".")).unwrap();
        let temp = lower.temp(Path::new(".")).unwrap();
        assert_eq!(fs::read_dir(dir.path().join(HIDDEN)).unwrap().count(), 1);
        drop(temp);
        assert_eq!(fs::read_dir(dir.path().join(HIDDEN)).unwrap().count(), 0);
    }

    #[test]
    fn second_open_is_refused() {
        let dir = test_dir();
        let first = Lower::open(dir.path()).unwrap();
        let error = Lower::open(dir.path()).err().expect("two at once");
        assert_eq!(error.kind(), io::ErrorKind::ResourceBusy);
        drop(first);
        Lower::open(dir.path()).unwrap();
    }

    #[test]
    fn leftover_temp_files_are_removed() {
        let dir = test_dir();
        let hidden = dir.path().join(HIDDEN);
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("tmp-1-1"), "from a crash").unwrap();
        fs::write(hidden.join("compressed"), "list").unwrap();
        let lower = Lower::open(dir.path()).unwrap();
        let mine = lower.temp(Path::new(".")).unwrap();
        lower.clean_hidden(Path::new("."));
        assert!(!hidden.join("tmp-1-1").exists());
        assert!(hidden.join("compressed").exists());
        assert_eq!(fs::read_dir(&hidden).unwrap().count(), 2, "the temporary file in use stays");
        drop(mine);
    }

    #[test]
    fn saved_content_is_no_leftover() {
        let dir = test_dir();
        let hidden = dir.path().join("sub").join(HIDDEN);
        fs::create_dir(dir.path().join("sub")).unwrap();
        let sub = Path::new("sub");
        let count = || fs::read_dir(&hidden).unwrap().count();
        let lower = Lower::open(dir.path()).unwrap();
        lower.hidden_dir(sub).unwrap();
        let save = |name: &str| {
            let mut temp = lower.temp(sub).unwrap();
            (&temp.file).write_all(name.as_bytes()).unwrap();
            lower.save(&mut temp, name.as_ref()).unwrap();
            assert_eq!(count(), 1);
            temp
        };
        drop(save("file"));
        assert_eq!(count(), 0);
        let long = "\u{e4}".repeat(120);
        let path = dir.path().join(save(&long).leave());
        drop(lower);

        let lower = Lower::open(dir.path()).unwrap();
        lower.clean_hidden(sub);
        lower.remove_hidden(sub, false);
        assert_eq!(fs::read_to_string(path).unwrap(), long);
        // But it goes with the folder
        lower.remove_hidden_if_alone(sub).unwrap();
        fs::remove_dir(dir.path().join("sub")).unwrap();
    }

    #[test]
    fn metadata_is_copied() {
        let dir = test_dir();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::write(&from, "x").unwrap();
        fs::write(&to, "y").unwrap();
        // FAT has no permissions, then there is nothing to copy
        let _ = fs::set_permissions(&from, fs::Permissions::from_mode(0o4751));
        let lower = Lower::open(dir.path()).unwrap();
        let has_xattrs = lower.set_xattr(Path::new("from"), "user.color".as_ref(), b"red", 0).is_ok();
        let _ = lower.set_xattr(Path::new("to"), "user.extra".as_ref(), b"1", 0);
        age(&from);
        let (from, to) = (File::open(from).unwrap(), File::options().write(true).open(to).unwrap());
        copy_metadata(&from, &to).unwrap();
        let (a, b) = (from.metadata().unwrap(), to.metadata().unwrap());
        assert_eq!((a.mode(), a.uid(), a.gid(), a.mtime()), (b.mode(), b.uid(), b.gid(), b.mtime()));
        if has_xattrs {
            assert_eq!(lower.get_xattr(Path::new("to"), "user.color".as_ref()).unwrap(), b"red");
            assert!(lower.get_xattr(Path::new("to"), "user.extra".as_ref()).is_err());
        }
    }

    #[test]
    fn hidden_folder_goes_with_its_folder() {
        let dir = test_dir();
        for name in ["empty", "full"] {
            fs::create_dir_all(dir.path().join(name).join(HIDDEN)).unwrap();
            fs::write(dir.path().join(name).join(HIDDEN).join("compressed"), "list").unwrap();
        }
        fs::write(dir.path().join("full/file"), "x").unwrap();
        let lower = Lower::open(dir.path()).unwrap();
        assert!(lower.remove_hidden_if_alone(Path::new("empty")).unwrap());
        assert!(!lower.remove_hidden_if_alone(Path::new("full")).unwrap());
        fs::remove_dir(dir.path().join("empty")).unwrap();
        assert!(dir.path().join("full").join(HIDDEN).join("compressed").exists());
    }

    #[test]
    fn case_probe_leaves_nothing() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        fs::write(dir.path().join("name"), "x").unwrap();
        assert_eq!(lower.case_insensitive(), dir.path().join("NAME").exists());
        assert!(!dir.path().join(HIDDEN).exists());
    }
}
