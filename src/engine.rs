//! Files as programs see them: opens, unpacks, compresses and swaps them.
//!
//! All handles of a file share one open file below, the `Backing`. So a file can be swapped
//! for its compressed or unpacked version while programs have it open.
//!
//! Locks are taken in this order: state of a file, tree, lists of a folder.
//!
//! Work that is called through `quickly` does not wait for long: if it would have to, it fails
//! with `WouldBlock` before it has changed anything, and can be tried again elsewhere.

use std::any::Any;
use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, IoSliceMut};
use std::ops::{Deref, DerefMut};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, TryLockError};
use std::time::{Duration, Instant};

use rustix::fs::{self as rfs, AtFlags, FileType, Mode, OFlags, RenameFlags, Timespec, Timestamps};
use rustix::io::{Errno, ReadWriteFlags};

use crate::crew::Crew;
use crate::format::{self, HEADER_LEN, NotOverwritten, Packed, Reader};
use crate::helpers::Helpers;
use crate::index::{Checked, Compressed, Index};
use crate::lower::{Claim, Lower, Meta, Stamp, Temp, can_be_replaced, copy_metadata, parent};
use crate::policy;
use crate::queue::Queue;
use crate::tree::{Id, ROOT, Tree};

pub struct Options {
    /// Of zstd, 1 to 22
    pub level: i32,
    /// The share of its size that a file must become smaller
    pub min_saving: f64,
    /// How long a file must stay closed
    pub delay: Duration,
    /// Do not rely on the lists being complete
    pub recheck: bool,
    /// How many may compress or unpack at the same time
    pub threads: usize,
}

/// Who a new file belongs to
#[derive(Clone, Copy, Debug)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

/// How a file is created
#[derive(Clone, Copy, Debug, Default)]
pub struct Creation {
    pub mode: u32,
    pub write: bool,
    /// Fail if it exists
    pub exclusive: bool,
    pub truncate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Compressed,
    /// It would not become smaller, and is now on the list of checked files
    NotWorthIt,
    /// A program has it open
    InUse,
    /// Compressed already, too small, not a file, or something would get lost
    Skipped,
    /// It was changed meanwhile
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Plain,
    /// Compressed, with the original size
    Packed(u64),
}

enum Data {
    Plain(File),
    Packed(Reader),
}

struct Backing {
    data: Data,
    read: bool,
    write: bool,
}

impl Backing {
    fn file(&self) -> &File {
        match &self.data {
            Data::Plain(file) => file,
            Data::Packed(reader) => reader.file(),
        }
    }

    fn plain(file: File) -> Backing {
        Backing { data: Data::Plain(file), read: true, write: false }
    }

    fn packed(reader: Reader) -> Backing {
        Backing { data: Data::Packed(reader), read: true, write: false }
    }
}

/// Lets the kernel read and write a plain file without asking us. Kept as long as the file is open.
pub type Direct = Arc<dyn Any + Send + Sync>;

/// The kernel reads that much at once
const SMALL_TO_READ: u64 = 128 << 10;

/// What a program gets when it opens a file
pub struct Opened {
    /// All handles of a file have the same, or all have none
    pub direct: Option<Direct>,
    /// False if we may only write to the file below
    pub readable: bool,
}

#[derive(Default)]
struct State {
    opens: u32,
    /// How many of them can write. As long as there are any, the file is plain.
    writers: u32,
    backing: Option<Arc<Backing>>,
    /// Set by the first one that opens the file, for all others too. The kernel then uses this
    /// very file, so it must not be swapped.
    direct: Option<Direct>,
    /// It was written, and nobody looked yet whether it looks like one of ours now
    unchecked: bool,
    /// What we found out, valid until the file changes
    known: Option<Known>,
    /// How often it was unpacked to be changed
    rewrites: u32,
}

/// The lists of a folder
struct Lists {
    index: Index,
    /// The saved list may say that it is complete
    promised: bool,
    /// So many compressed files are about to get a name in the folder, see `Arrival`
    arriving: u32,
}

impl Deref for Lists {
    type Target = Index;

    fn deref(&self) -> &Index {
        &self.index
    }
}

impl DerefMut for Lists {
    fn deref_mut(&mut self) -> &mut Index {
        &mut self.index
    }
}

/// Exists while a compressed file gets a name in a folder, until it is listed there.
///
/// Before that the saved list is taken back if it says that it is complete, otherwise nobody
/// would recognize the file after a crash.
struct Arrival {
    folder: u64,
    node: Arc<Node>,
}

impl Drop for Arrival {
    fn drop(&mut self) {
        if let Some(lists) = &mut *self.node.lists.lock().unwrap() {
            lists.arriving = lists.arriving.saturating_sub(1);
        }
    }
}

/// What a file was when we looked
#[derive(Clone, Copy)]
struct Known {
    stamp: Stamp,
    layout: Layout,
    /// We looked into the file, and not only at the lists
    seen: bool,
}

#[derive(Default)]
pub struct Node {
    state: Mutex<State>,
    /// Of a folder, once needed
    lists: Mutex<Option<Lists>>,
    /// Counts changes, to notice them while compressing
    version: AtomicU64,
}

pub struct Engine {
    lower: Lower,
    options: Options,
    tree: RwLock<Tree<Node>>,
    /// Folders whose lists must be saved
    unsaved: Mutex<BTreeSet<u64>>,
    /// Folders whose saved lists may be incomplete
    unsure: Mutex<BTreeSet<u64>>,
    /// How many files were taken from the queue and are not done
    working: AtomicUsize,
    /// Those who compress files from the queue
    crew: Crew,
    /// Those who work because somebody waits for it
    urgent: Crew,
    queue: Queue,
    helpers: Helpers,
    /// The filesystem below cannot say whether data is in memory
    cannot_tell: AtomicBool,
    /// Told when a file was swapped, because its metadata changed a little
    swapped: OnceLock<Box<dyn Fn(u64) + Send + Sync>>,
    /// Held while a file is overwritten in place
    rewriting: Mutex<()>,
}

/// An entry of a folder. The inode is `None` if the kernel does not know it yet.
pub type Entry = (Option<u64>, FileType, OsString);

fn stale() -> io::Error {
    Errno::STALE.into()
}

fn is(error: &io::Error, errnos: &[Errno]) -> bool {
    Errno::from_io_error(error).is_some_and(|errno| errnos.contains(&errno))
}

thread_local! {
    static QUICK: Cell<bool> = const { Cell::new(false) };
}

/// See the top of this file.
pub fn quickly<T>(work: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            QUICK.set(false);
        }
    }
    QUICK.set(true);
    let _reset = Reset;
    work()
}

/// Must be called before anything that takes long.
fn may_wait() -> io::Result<()> {
    if QUICK.get() { Err(io::ErrorKind::WouldBlock.into()) } else { Ok(()) }
}

fn lock(node: &Node) -> io::Result<MutexGuard<'_, State>> {
    match node.state.try_lock() {
        Ok(state) => Ok(state),
        Err(TryLockError::WouldBlock) => {
            may_wait()?;
            Ok(node.state.lock().unwrap())
        }
        Err(TryLockError::Poisoned(error)) => panic!("{error}"),
    }
}

/// Whether a program wrote something that we would take for a compressed file
fn looks_like_ours(state: &State) -> bool {
    match state.backing.as_deref() {
        Some(Backing { data: Data::Plain(file), read: true, .. }) => {
            format::logical_size(file).is_ok_and(|size| size.is_some())
        }
        // We could not look, `wrap` can perhaps
        Some(Backing { data: Data::Plain(_), .. }) => true,
        _ => false,
    }
}

/// Reads only what is in memory.
fn read_from_memory(file: &File, buf: &mut [u8], offset: u64) -> rustix::io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        let rest = &mut [IoSliceMut::new(&mut buf[done..])];
        match rustix::io::preadv2(file, rest, offset + done as u64, ReadWriteFlags::NOWAIT)? {
            0 => break,
            n => done += n,
        }
    }
    Ok(done)
}

impl Engine {
    pub fn new(lower: Lower, options: Options) -> Engine {
        let tree = Tree::new(Node::default(), lower.case_insensitive());
        Engine {
            lower,
            crew: Crew::new(options.threads),
            urgent: Crew::new(options.threads),
            options,
            tree: RwLock::new(tree),
            unsaved: Mutex::default(),
            unsure: Mutex::default(),
            working: AtomicUsize::new(0),
            queue: Queue::default(),
            helpers: Helpers::new(16),
            cannot_tell: AtomicBool::new(false),
            swapped: OnceLock::new(),
            rewriting: Mutex::new(()),
        }
    }

    pub fn helpers(&self) -> &Helpers {
        &self.helpers
    }

    /// Must not call the engine.
    pub fn when_swapped(&self, tell: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.swapped.set(Box::new(tell));
    }

    pub fn lower(&self) -> &Lower {
        &self.lower
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    fn node(&self, ino: u64) -> io::Result<Arc<Node>> {
        self.tree.read().unwrap().get(ino).ok_or_else(stale)
    }

    // The lists of a folder

    fn with_lists<T>(&self, tree: &Tree<Node>, folder: u64, f: impl FnOnce(&mut Lists) -> T) -> Option<T> {
        let (node, path) = (tree.get(folder)?, tree.path(folder)?);
        let mut lists = node.lists.lock().unwrap();
        let lists = lists.get_or_insert_with(|| {
            self.lower.clean_hidden(&path);
            let mut index = Index::load(&self.lower, &path);
            let promised = index.complete;
            index.complete &= !self.options.recheck;
            if !index.complete && self.unsure.lock().unwrap().insert(folder) {
                tree.pin(folder);
            }
            Lists { index, promised, arriving: 0 }
        });
        Some(f(lists))
    }

    /// Must be called before a compressed file gets a name in the folder.
    fn announce(&self, tree: &Tree<Node>, folder: u64) -> io::Result<Arrival> {
        self.with_lists(tree, folder, |_| ()).ok_or_else(stale)?;
        let (node, path) = (tree.get(folder).ok_or_else(stale)?, tree.path(folder).ok_or_else(stale)?);
        {
            let mut lists = node.lists.lock().unwrap();
            let lists = lists.as_mut().ok_or_else(stale)?;
            if lists.promised {
                may_wait()?;
                Index::take_back(&self.lower, &path)?;
                lists.promised = false;
            }
            lists.arriving += 1;
        }
        // The list has to be written again, even if nothing comes of it
        if self.unsaved.lock().unwrap().insert(folder) {
            tree.pin(folder);
        }
        Ok(Arrival { folder, node })
    }

    /// The same for the folder that this file is in now. None if it has no name any more.
    fn announce_here(&self, ino: u64) -> io::Result<Option<Arrival>> {
        let tree = self.tree.read().unwrap();
        tree.name(ino).map(|(folder, _)| self.announce(&tree, folder)).transpose()
    }

    /// Changes the lists, `edit` returns whether it did.
    fn edit_lists(&self, tree: &Tree<Node>, folder: u64, edit: impl FnOnce(&mut Lists) -> bool) {
        if self.with_lists(tree, folder, edit) == Some(true) && self.unsaved.lock().unwrap().insert(folder) {
            tree.pin(folder);
        }
    }

    fn list(&self, ino: u64, compressed: Option<Compressed>, checked: Option<Checked>) {
        let tree = self.tree.read().unwrap();
        if let Some((folder, name)) = tree.name(ino) {
            self.edit_lists(&tree, folder, |lists| set_entry(lists, name, (compressed, checked)));
        }
    }

    /// What was found out about the file, or about its content before a change
    fn checked(&self, ino: u64) -> Option<Checked> {
        let tree = self.tree.read().unwrap();
        let (folder, name) = tree.name(ino)?;
        self.with_lists(&tree, folder, |lists| lists.checked.get(name).copied())?
    }

    fn is_checked(&self, ino: u64, meta: &Meta) -> bool {
        self.checked(ino).is_some_and(|entry| entry.is_current(meta.size, meta.mtime))
    }

    pub fn has_unsaved_lists(&self) -> bool {
        !self.unsaved.lock().unwrap().is_empty()
    }

    pub fn save_lists(&self) {
        let folders = std::mem::take(&mut *self.unsaved.lock().unwrap());
        for folder in folders {
            // Nothing else may change the folder, because its times are restored
            let mut tree = self.tree.write().unwrap();
            if let (Some(node), Some(path)) = (tree.get(folder), tree.path(folder))
                && let Some(lists) = &mut *node.lists.lock().unwrap()
            {
                let complete = lists.index.complete;
                lists.index.complete &= lists.arriving == 0;
                // Until we know what was written
                lists.promised = true;
                match lists.index.save(&self.lower, &path) {
                    Ok(promised) => lists.promised = promised,
                    Err(error) => log::warn!("cannot save the lists of {}: {error}", path.display()),
                }
                lists.index.complete = complete;
            }
            tree.unpin(folder);
        }
    }

    /// Forgets the lists of a folder and removes its hidden folder.
    #[allow(clippy::readonly_write_lock)] // Nobody may use the lists or the folder meanwhile
    pub fn remove_lists(&self, folder: u64) {
        let tree = self.tree.write().unwrap();
        if let (Some(node), Some(path)) = (tree.get(folder), tree.path(folder)) {
            *node.lists.lock().unwrap() = None;
            self.lower.remove_hidden(&path, false);
        }
    }

    // What a file is

    /// Does something with a file or folder by its path. The tree is not locked meanwhile, because
    /// a disk can be slow. If a folder above was renamed at the same time, it is done again.
    fn by_path<T>(&self, ino: u64, work: impl Fn(&Path) -> io::Result<T>) -> io::Result<T> {
        let path = || self.tree.read().unwrap().path(ino).ok_or_else(stale);
        let mut before = path()?;
        loop {
            let result = work(&before);
            let after = path()?;
            if after == before {
                return result;
            }
            before = after;
        }
    }

    /// The metadata of the file below
    fn below(&self, ino: u64, state: &State) -> io::Result<Meta> {
        if let Some(backing) = &state.backing {
            return Meta::of(backing.file());
        }
        self.by_path(ino, |path| self.lower.stat(path))
    }

    fn layout(&self, ino: u64, state: &mut State, meta: &Meta) -> io::Result<Layout> {
        if !meta.is_file() || state.writers > 0 {
            return Ok(Layout::Plain);
        }
        if let Some(known) = state.known
            && known.stamp == meta.stamp()
        {
            return Ok(known.layout);
        }
        let mut seen = true;
        let layout = match state.backing.as_deref() {
            Some(Backing { data: Data::Plain(_), .. }) => Layout::Plain,
            Some(Backing { data: Data::Packed(reader), .. }) => Layout::Packed(reader.size()),
            None => match self.listed(ino, meta) {
                Some(layout) => {
                    seen = false;
                    layout
                }
                None => self.look(ino, meta)?,
            },
        };
        state.known = Some(Known { stamp: meta.stamp(), layout, seen });
        Ok(layout)
    }

    /// Like `layout`, but does not rely on the lists. Somebody may have changed the source while it
    /// was not mounted, and this must be right before a file is used.
    fn certain_layout(&self, ino: u64, state: &mut State, meta: &Meta) -> io::Result<Layout> {
        let layout = self.layout(ino, state, meta)?;
        if !meta.is_file() || state.writers > 0 || state.known.is_none_or(|known| known.seen) {
            return Ok(layout);
        }
        let found = self.look(ino, meta)?;
        state.known = Some(Known { stamp: meta.stamp(), layout: found, seen: true });
        if found != layout {
            log::info!("inode {ino} is not what the lists say, the source was changed from outside");
            if let Layout::Packed(size) = found {
                self.list(ino, Some(Compressed { size, stored: meta.size, mtime: meta.mtime }), None);
            }
            // The kernel knows a wrong size
            self.tell(ino);
        }
        Ok(found)
    }

    /// What the lists say about this version of a file, if they know it
    fn listed(&self, ino: u64, meta: &Meta) -> Option<Layout> {
        let tree = self.tree.read().unwrap();
        let Some((folder, name)) = tree.name(ino) else { return Some(Layout::Plain) };
        self.listed_as(&tree, folder, name, meta)
    }

    fn listed_as(&self, tree: &Tree<Node>, folder: u64, name: &OsStr, meta: &Meta) -> Option<Layout> {
        self.with_lists(tree, folder, |lists| match lists.compressed.get(name) {
            Some(entry) => ((entry.stored, entry.mtime) == (meta.size, meta.mtime)).then_some(Layout::Packed(entry.size)),
            None => {
                let checked = lists.checked.get(name);
                let is_checked = checked.is_some_and(|entry| entry.is_current(meta.size, meta.mtime));
                let complete = lists.complete && lists.arriving == 0;
                (complete || is_checked).then_some(Layout::Plain)
            }
        })?
    }

    /// Looks into the file itself.
    fn look(&self, ino: u64, meta: &Meta) -> io::Result<Layout> {
        self.by_path(ino, |path| self.look_at(path, meta))
    }

    fn look_at(&self, path: &Path, meta: &Meta) -> io::Result<Layout> {
        if !meta.is_file() || meta.size < HEADER_LEN as u64 {
            return Ok(Layout::Plain);
        }
        let file = self.lower.open_file(path, OFlags::RDONLY | OFlags::NONBLOCK);
        match file.and_then(|file| format::logical_size(&file)) {
            // We never leave a compressed file that we cannot read
            Err(error) if is(&error, &[Errno::ACCESS, Errno::PERM]) => Ok(Layout::Plain),
            size => Ok(size?.map_or(Layout::Plain, Layout::Packed)),
        }
    }

    /// What the list of compressed files must say about a file
    fn entry_for(
        &self,
        tree: &Tree<Node>,
        folder: u64,
        name: &OsStr,
        path: &Path,
        meta: &Meta,
    ) -> io::Result<Option<Compressed>> {
        let layout = match self.listed_as(tree, folder, &tree.known_name(folder, name), meta) {
            _ if !meta.is_file() => Layout::Plain,
            Some(layout) => layout,
            None => self.look_at(path, meta)?,
        };
        Ok(match layout {
            Layout::Packed(size) => Some(Compressed { size, stored: meta.size, mtime: meta.mtime }),
            Layout::Plain => None,
        })
    }

    /// Before unmounting: saves also what was not worth the time until now.
    pub fn save_all_lists(&self) {
        const TIME: Duration = Duration::from_secs(1);
        self.save_lists();
        let start = Instant::now();
        let unsure = std::mem::take(&mut *self.unsure.lock().unwrap());
        for folder in unsure {
            if start.elapsed() < TIME {
                // Looks into no files, only takes the folders where that is not needed
                let _ = self.check_folder(folder, &mut || false);
                self.save_lists();
            }
            self.unpin(folder);
        }
    }

    pub fn has_unsure_folders(&self) -> bool {
        !self.unsure.lock().unwrap().is_empty()
    }

    /// Looks into all files of the folders whose lists may be incomplete, because of a crash or
    /// because an older version made them. Goes on later if `go_on` says no.
    pub fn check_folders(&self, go_on: &mut dyn FnMut() -> bool) {
        loop {
            let Some(folder) = self.unsure.lock().unwrap().first().copied() else { return };
            match self.check_folder(folder, go_on) {
                Ok(false) => return,
                Ok(true) => {}
                // It stays as it is until the next start
                Err(error) => log::info!("cannot check a folder: {error}"),
            }
            self.unsure.lock().unwrap().remove(&folder);
            self.unpin(folder);
        }
    }

    fn check_folder(&self, folder: u64, go_on: &mut dyn FnMut() -> bool) -> io::Result<bool> {
        let known = self.with_lists(&self.tree.read().unwrap(), folder, |lists| lists.complete) == Some(true);
        let names = if known { Vec::new() } else { self.by_path(folder, |path| self.lower.list(path))? };
        for (name, kind) in names {
            if !go_on() {
                return Ok(false);
            }
            if !matches!(kind, FileType::RegularFile | FileType::Unknown) {
                continue;
            }
            // No file is replaced or renamed meanwhile
            let tree = self.tree.read().unwrap();
            let path = tree.path(folder).ok_or_else(stale)?.join(&name);
            let entry = match self.lower.stat(&path) {
                Ok(meta) => self.entry_for(&tree, folder, &name, &path, &meta)?,
                Err(error) if is(&error, &[Errno::NOENT]) => continue,
                Err(error) => return Err(error),
            };
            if entry.is_some() {
                self.edit_lists(&tree, folder, |lists| set_entry(lists, &name, (entry, None)));
            }
        }
        // What came into the folder meanwhile was listed then
        let tree = self.tree.read().unwrap();
        self.edit_lists(&tree, folder, |lists| {
            lists.complete = true;
            !lists.promised
        });
        Ok(true)
    }

    fn tell(&self, ino: u64) {
        if let Some(tell) = self.swapped.get() {
            tell(ino);
        }
    }

    pub fn stat(&self, ino: u64) -> io::Result<Meta> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        self.stat_locked(ino, &mut state)
    }

    fn stat_locked(&self, ino: u64, state: &mut State) -> io::Result<Meta> {
        let mut meta = self.below(ino, state)?;
        if let Layout::Packed(size) = self.layout(ino, state, &meta)? {
            meta.size = size;
        }
        Ok(meta)
    }

    /// The size of the compressed file, `None` if it is not compressed
    pub fn stored_size(&self, ino: u64) -> io::Result<Option<u64>> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        let meta = self.below(ino, &state)?;
        let layout = self.layout(ino, &mut state, &meta)?;
        Ok(matches!(layout, Layout::Packed(_)).then_some(meta.size))
    }

    // Replacing files

    /// A temporary file next to this file
    #[allow(clippy::readonly_write_lock)] // Nobody may remove the hidden folder meanwhile
    fn temp(&self, ino: u64) -> io::Result<Temp<'_>> {
        let tree = self.tree.write().unwrap();
        let path = tree.path(ino);
        let folder = path.as_deref().map_or(Path::new("."), parent);
        self.lower.hidden_dir(folder)?;
        self.lower.temp(folder)
    }

    /// Puts the temporary file in the place of the file, unless that changed.
    ///
    /// With `unused`, the open file, only if nobody else uses it, otherwise fails with `EAGAIN`.
    /// The arrival of a compressed file must be kept until it is listed.
    fn swap(
        &self,
        ino: u64,
        temp: &mut Temp,
        expected: Stamp,
        unused: Option<&File>,
        packed: bool,
    ) -> io::Result<Option<Arrival>> {
        let (tree, arrival) = loop {
            let arrival = if packed { self.announce_here(ino)? } else { None };
            let tree = self.tree.write().unwrap();
            // It may have been moved to another folder meanwhile
            let folder = tree.name(ino).map(|(folder, _)| folder);
            if !packed || folder == arrival.as_ref().map(|arrival| arrival.folder) {
                break (tree, arrival);
            }
        };
        let path = tree.path(ino).ok_or(Errno::NOENT)?;
        let meta = self.lower.stat(&path)?;
        if meta.nlink > 1 {
            return Err(Errno::MLINK.into());
        }
        // Now that we have the tree, no thread that has it can wait for the claim to end
        let claim = unused.map(|file| Claim::new(file).ok_or(Errno::AGAIN)).transpose()?;
        if meta.stamp() != expected {
            return Err(stale());
        }
        self.lower.swap_in(temp, &path)?;
        drop(claim);
        Ok(arrival)
    }

    /// Gives the file the content of the temporary file, whatever it takes.
    fn install(
        &self,
        ino: u64,
        mut temp: Temp,
        old: &File,
        meta: &Meta,
        packed: bool,
    ) -> io::Result<File> {
        let swapped = copy_metadata(old, &temp.file)
            .and_then(|()| temp.file.sync_all())
            .and_then(|()| self.swap(ino, &mut temp, meta.stamp(), None, packed));
        match swapped {
            Ok(_) => {
                // A program may sync the file and rely on it being there after a crash
                let tree = self.tree.read().unwrap();
                let path = tree.path(ino).unwrap_or_default();
                self.lower.sync_folder(parent(&path))?;
                temp.file.try_clone()
            }
            // Deleted, only open handles are left
            Err(error) if is(&error, &[Errno::NOENT]) => temp.file.try_clone(),
            Err(error)
                if error.kind() == io::ErrorKind::Unsupported
                    || is(&error, &[Errno::ACCESS, Errno::PERM, Errno::ROFS, Errno::MLINK, Errno::OPNOTSUPP]) =>
            {
                log::debug!("rewriting a file in place: {error}");
                self.rewrite(ino, temp, meta)
            }
            Err(error) => Err(error),
        }
    }

    /// Gives a file that cannot be replaced the content of the temporary file.
    fn rewrite(&self, ino: u64, mut temp: Temp, meta: &Meta) -> io::Result<File> {
        let file = self.open_below(ino, None, OFlags::RDWR)?;
        let path = self.tree.read().unwrap().path(ino).ok_or(Errno::NOENT)?;
        if temp.file.metadata()?.len() > 0 {
            // If we do not get to the end, nothing else has the content any more
            self.lower.save(&mut temp, path.file_name().unwrap_or_default())?;
        }
        let _others_wait = self.rewriting.lock().unwrap();
        let result = format::overwrite(&temp.file, &file);
        let _ = rfs::futimens(&file, &times(Some(meta.atime), Some(meta.mtime)));
        result.map_err(|NotOverwritten { error, damaged }| {
            if damaged {
                let saved = temp.leave();
                log::error!(
                    "{} is damaged, it could not be overwritten: {error}. Its content is in {}",
                    path.display(),
                    saved.display()
                );
            }
            error
        })?;
        Ok(file)
    }

    /// Unpacks the file if it is compressed. With `empty` its content is not needed any more.
    fn make_plain(&self, ino: u64, node: &Node, state: &mut State, empty: bool) -> io::Result<()> {
        let meta = self.below(ino, state)?;
        // If it becomes empty it does not matter what it was
        let layout = if empty { self.layout(ino, state, &meta)? } else { self.certain_layout(ino, state, &meta)? };
        if layout == Layout::Plain {
            return Ok(());
        }
        may_wait()?;
        self.open_backing(ino, state, false)?;
        let backing = state.backing.clone().ok_or_else(stale)?;
        let Data::Packed(reader) = &backing.data else { return Ok(()) };
        node.version.fetch_add(1, Ordering::Relaxed);
        let temp = self.temp(ino)?;
        if !empty {
            format::unpack(reader, &temp.file, &self.urgent)?;
        }
        let file = self.install(ino, temp, reader.file(), &meta, false)?;
        state.backing = Some(Arc::new(Backing { data: Data::Plain(file), read: true, write: true }));
        state.known = None;
        state.rewrites += 1;
        self.list(ino, None, None);
        Ok(())
    }

    /// A program wrote a file that looks like one of ours. Packs it, so that it reads back
    /// as it was written.
    fn wrap(&self, ino: u64, state: &mut State) -> io::Result<()> {
        if self.tree.read().unwrap().path(ino).is_none() {
            return Ok(());
        }
        let file = self.open_below(ino, None, OFlags::RDONLY)?;
        if format::logical_size(&file)?.is_none() {
            return Ok(());
        }
        let meta = Meta::of(&file)?;
        let temp = self.temp(ino)?;
        format::pack(&file, &temp.file, 1, u64::MAX, &self.urgent, &mut || true)?;
        let _arrival = self.announce_here(ino)?;
        let packed = self.install(ino, temp, &file, &meta, true)?;
        state.backing = Reader::open(packed)?.map(|reader| Arc::new(Backing::packed(reader)));
        state.known = None;
        self.list_compressed(ino, state)
    }

    /// Turns a file that nobody has open back into a plain file. Returns whether it was compressed.
    ///
    /// For leaving squeezefs. What a program wrote is what remains, even if that looks compressed.
    pub fn unpack(&self, ino: u64) -> io::Result<bool> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        let before = state.rewrites;
        let result = self.make_plain(ino, &node, &mut state, false);
        state.backing = None;
        result.map(|()| state.rewrites != before)
    }

    fn list_compressed(&self, ino: u64, state: &mut State) -> io::Result<()> {
        let meta = self.below(ino, state)?;
        if let Layout::Packed(size) = self.layout(ino, state, &meta)? {
            self.list(ino, Some(Compressed { size, stored: meta.size, mtime: meta.mtime }), None);
        }
        Ok(())
    }

    // Open files

    /// Opens the file below by name, or again through a handle if it was deleted.
    fn open_below(&self, ino: u64, backing: Option<&Backing>, flags: OFlags) -> io::Result<File> {
        let tree = self.tree.read().unwrap();
        match (tree.path(ino), backing) {
            (Some(path), _) => self.lower.open_file(&path, flags),
            (None, Some(backing)) => {
                let path = format!("/proc/self/fd/{}", backing.file().as_raw_fd());
                Ok(rfs::open(path, flags | OFlags::CLOEXEC, Mode::empty())?.into())
            }
            (None, None) => Err(stale()),
        }
    }

    /// Makes sure that the shared open file can be read, or written.
    fn open_backing(&self, ino: u64, state: &mut State, write: bool) -> io::Result<()> {
        let old = state.backing.clone();
        let old = old.as_deref();
        if old.is_some_and(|old| if write { old.write } else { old.read }) {
            return Ok(());
        }
        let backing = if write || old.is_some_and(|old| old.write) {
            match self.open_below(ino, old, OFlags::RDWR) {
                Ok(file) => Backing { data: Data::Plain(file), read: true, write: true },
                Err(error) if write && is(&error, &[Errno::ACCESS]) => {
                    let file = self.open_below(ino, old, OFlags::WRONLY)?;
                    Backing { data: Data::Plain(file), read: false, write: true }
                }
                Err(error) => return Err(error),
            }
        } else {
            let meta = self.below(ino, state)?;
            let packed = match self.certain_layout(ino, state, &meta)? {
                Layout::Packed(_) => Reader::open(self.open_below(ino, old, OFlags::RDONLY)?)?,
                Layout::Plain => None,
            };
            let layout = packed.as_ref().map_or(Layout::Plain, |reader| Layout::Packed(reader.size()));
            state.known = Some(Known { stamp: meta.stamp(), layout, seen: true });
            match packed {
                Some(reader) => Backing::packed(reader),
                None => Backing::plain(self.open_below(ino, old, OFlags::RDONLY)?),
            }
        };
        state.backing = Some(Arc::new(backing));
        Ok(())
    }

    pub fn open(&self, ino: u64, write: bool, truncate: bool) -> io::Result<()> {
        self.open_with(ino, write, truncate, &|_| None).map(drop)
    }

    /// Asks `direct` whether the kernel may use a plain file itself, if nobody has it open yet.
    pub fn open_with(
        &self,
        ino: u64,
        write: bool,
        truncate: bool,
        direct: &dyn Fn(&File) -> Option<Direct>,
    ) -> io::Result<Opened> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        let result = self.open_locked(ino, &node, &mut state, write, truncate);
        if result.is_err() {
            if state.opens == 0 {
                state.backing = None;
            }
            result?;
        }
        Ok(self.opened(ino, &mut state, write, direct))
    }

    fn open_locked(
        &self,
        ino: u64,
        node: &Node,
        state: &mut State,
        write: bool,
        truncate: bool,
    ) -> io::Result<()> {
        if write || truncate {
            self.make_plain(ino, node, state, truncate)?;
            node.version.fetch_add(1, Ordering::Relaxed);
        }
        self.open_backing(ino, state, write || truncate)?;
        if truncate {
            let file = state.backing.as_ref().ok_or_else(stale)?.file();
            file.set_len(0)?;
            // It may have been empty already
            rfs::futimens(file, &times(None, None))?;
            state.known = None;
        }
        Ok(())
    }

    /// Counts a new handle.
    fn opened(
        &self,
        ino: u64,
        state: &mut State,
        write: bool,
        direct: &dyn Fn(&File) -> Option<Direct>,
    ) -> Opened {
        let backing = state.backing.as_deref();
        if state.opens == 0 {
            // To only read a small file, the preparation takes longer than it saves
            let small = state.known.is_some_and(|known| known.stamp.size <= SMALL_TO_READ);
            state.direct = match backing.map(|backing| &backing.data) {
                Some(Data::Plain(file)) if write || !small => direct(file),
                _ => None,
            };
        }
        let readable = backing.is_some_and(|backing| backing.read);
        state.opens += 1;
        state.writers += u32::from(write);
        self.unqueue(ino);
        Opened { direct: state.direct.clone(), readable }
    }

    pub fn close(&self, ino: u64, write: bool) -> io::Result<()> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        let wrap = state.opens <= 1 && (write || state.unchecked) && looks_like_ours(&state);
        if wrap {
            // This takes long
            may_wait()?;
        }
        state.opens = state.opens.saturating_sub(1);
        if write {
            state.writers = state.writers.saturating_sub(1);
            self.written(ino, &node, &mut state);
        }
        if state.opens == 0 {
            self.closed(ino, &mut state, wrap);
        }
        Ok(())
    }

    /// After a change
    fn written(&self, ino: u64, node: &Node, state: &mut State) {
        node.version.fetch_add(1, Ordering::Relaxed);
        state.known = None;
        state.unchecked = true;
        // Its size and time may be the same as before
        self.list(ino, None, self.checked(ino).map(Checked::outdated));
    }

    /// After the last handle was closed
    fn closed(&self, ino: u64, state: &mut State, wrap: bool) {
        state.unchecked = false;
        if wrap
            && let Err(error) = self.wrap(ino, state)
        {
            log::warn!("cannot check a written file: {error}");
        }
        state.backing = None;
        state.direct = None;
        self.enqueue(ino, state, self.delay_after(state.rewrites));
    }

    fn backing(&self, ino: u64) -> io::Result<Arc<Backing>> {
        lock(&*self.node(ino)?)?.backing.clone().ok_or_else(|| Errno::BADF.into())
    }

    /// Reads from an open file that we got before, or from what took its place.
    ///
    /// A compressed file may be rewritten in place meanwhile. Then its pieces are not there any
    /// more, but the file is not damaged.
    fn read_from(
        &self,
        ino: u64,
        backing: &mut Arc<Backing>,
        buf: &mut [u8],
        offset: u64,
    ) -> io::Result<usize> {
        loop {
            let error = match &backing.data {
                Data::Plain(file) => return format::read_up_to(file, buf, offset),
                Data::Packed(reader) => match reader.read_at(buf, offset) {
                    Ok(n) => return Ok(n),
                    Err(error) => error,
                },
            };
            *backing = self.successor(ino, backing).ok_or(error)?;
        }
    }

    /// What took the place of an open file that we cannot read any more, if anything did
    fn successor(&self, ino: u64, old: &Arc<Backing>) -> Option<Arc<Backing>> {
        let node = self.node(ino).ok()?;
        // This waits for the end of the rewriting
        let mut state = lock(&node).ok()?;
        let now = state.backing.clone()?;
        if !Arc::ptr_eq(&now, old) {
            return Some(now);
        }
        // If somebody made a hard link outside while we were mounted, the other name can be another
        // inode to us, and the file was rewritten through that.
        let Data::Packed(reader) = &old.data else { return None };
        let _end = self.rewriting.lock().unwrap();
        let file = reader.file().try_clone().ok()?;
        if format::logical_size(&file).ok()?.is_some() || file.metadata().ok()?.len() != reader.size() {
            return None;
        }
        let plain = Arc::new(Backing::plain(file));
        state.backing = Some(plain.clone());
        state.known = None;
        Some(plain)
    }

    pub fn read(&self, ino: u64, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut backing = self.backing(ino)?;
        match &backing.data {
            Data::Plain(file) => {
                if QUICK.get() && !self.cannot_tell.load(Ordering::Relaxed) {
                    match read_from_memory(file, buf, offset) {
                        Err(Errno::OPNOTSUPP | Errno::NOSYS | Errno::INVAL) => {
                            self.cannot_tell.store(true, Ordering::Relaxed);
                        }
                        result => return Ok(result?),
                    }
                }
                format::read_up_to(file, buf, offset)
            }
            Data::Packed(reader) => {
                let ready = if QUICK.get() { Some(reader.read_ready(buf, offset)?) } else { None };
                for index in reader.ahead(offset, buf.len()) {
                    let backing = backing.clone();
                    self.helpers.run(move || {
                        if let Data::Packed(reader) = &backing.data {
                            reader.prepare(index);
                        }
                    });
                }
                ready.map_or_else(|| self.read_from(ino, &mut backing, buf, offset), Ok)
            }
        }
    }

    /// Copies data between open files, returns how much. Less than asked for does not mean the end,
    /// only 0 does.
    pub fn copy(&self, from: u64, from_at: u64, to: u64, to_at: u64, len: u64) -> io::Result<u64> {
        const MOST: u64 = 128 << 20;
        const MOST_BY_HAND: usize = 8 << 20;
        let (mut source, to) = (self.backing(from)?, self.backing(to)?);
        if let Data::Plain(file) = &source.data {
            let (mut from_at, mut to_at) = (from_at, to_at);
            let len = len.min(MOST) as usize;
            match rfs::copy_file_range(file, Some(&mut from_at), to.file(), Some(&mut to_at), len) {
                Err(Errno::XDEV | Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS | Errno::BADF) => {}
                result => return Ok(result? as u64),
            }
        }
        let len = len.min(MOST_BY_HAND as u64) as usize;
        let mut buf = vec![0; format::CHUNK];
        let mut done = 0;
        while done < len {
            let part = &mut buf[..format::CHUNK.min(len - done)];
            let at = from_at + done as u64;
            let n = self.read_from(from, &mut source, part, at)?;
            if n == 0 {
                break;
            }
            to.file().write_all_at(&part[..n], to_at + done as u64)?;
            done += n;
        }
        Ok(done as u64)
    }

    /// A program that was changed must not keep the rights of its owner. The filesystem below sees
    /// to that, unless we are root.
    pub fn drop_rights(&self, ino: u64) -> io::Result<()> {
        let meta = self.stat(ino)?;
        let group = if meta.mode & 0o010 != 0 { Mode::SGID.bits() } else { 0 };
        let rights = meta.mode & (Mode::SUID.bits() | group);
        if meta.is_file() && rights != 0 {
            self.set_mode(ino, meta.mode & 0o7777 & !rights)?;
        }
        Ok(())
    }

    pub fn write(&self, ino: u64, data: &[u8], offset: u64) -> io::Result<()> {
        self.backing(ino)?.file().write_all_at(data, offset)
    }

    pub fn sync(&self, ino: u64, only_data: bool) -> io::Result<()> {
        let backing = self.backing(ino)?;
        if only_data { backing.file().sync_data() } else { backing.file().sync_all() }
    }

    /// Reports errors that the filesystem below only reports on close.
    pub fn flush(&self, ino: u64) -> io::Result<()> {
        let copy = rustix::io::dup(self.backing(ino)?.file())?;
        // SAFETY: the descriptor is ours and not used again
        match unsafe { libc::close(std::os::fd::IntoRawFd::into_raw_fd(copy)) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn allocate(&self, ino: u64, offset: u64, len: u64, mode: rfs::FallocateFlags) -> io::Result<()> {
        Ok(rfs::fallocate(self.backing(ino)?.file(), mode, offset, len)?)
    }

    /// The next data or the next hole
    pub fn seek(&self, ino: u64, offset: u64, data: bool) -> io::Result<u64> {
        match &self.backing(ino)?.data {
            Data::Plain(file) => {
                let to = if data { rfs::SeekFrom::Data(offset) } else { rfs::SeekFrom::Hole(offset) };
                Ok(rfs::seek(file, to)?)
            }
            Data::Packed(reader) if offset >= reader.size() => Err(Errno::NXIO.into()),
            Data::Packed(reader) => Ok(if data { offset } else { reader.size() }),
        }
    }

    pub fn truncate(&self, ino: u64, size: u64) -> io::Result<()> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        let plain = self.make_plain(ino, &node, &mut state, size == 0);
        let result = match plain {
            Ok(()) => {
                let result = self
                    .open_backing(ino, &mut state, true)
                    .and_then(|()| self.backing_of(&state)?.file().set_len(size));
                self.written(ino, &node, &mut state);
                result
            }
            error => error,
        };
        if state.opens == 0 {
            let wrap = state.unchecked && looks_like_ours(&state);
            self.closed(ino, &mut state, wrap);
        }
        result
    }

    fn backing_of(&self, state: &State) -> io::Result<Arc<Backing>> {
        state.backing.clone().ok_or_else(stale)
    }

    // Compressing

    /// How long to wait after the file was closed: longer if it is changed again and again
    pub fn delay(&self, ino: u64) -> Duration {
        let rewrites = self.node(ino).map_or(0, |node| node.state.lock().unwrap().rewrites);
        self.delay_after(rewrites)
    }

    fn delay_after(&self, rewrites: u32) -> Duration {
        self.options.delay * 4u32.pow(rewrites.min(5))
    }

    /// How many files wait to be compressed, with those that are being compressed
    pub fn waiting(&self) -> usize {
        self.queue.len() + self.working.load(Ordering::Relaxed)
    }

    pub fn crew(&self) -> &Crew {
        &self.crew
    }

    pub fn urgent_crew(&self) -> &Crew {
        &self.urgent
    }

    /// Compresses a file from the queue.
    pub fn work_on(&self, ino: u64, go_on: &mut (dyn FnMut() -> bool + Send)) -> io::Result<Outcome> {
        self.working.fetch_add(1, Ordering::Relaxed);
        let result = self.compress_with(&self.crew, ino, go_on);
        self.working.fetch_sub(1, Ordering::Relaxed);
        self.unpin(ino);
        result
    }

    /// Nobody will tell us when a file is not used any more that was not opened here, or is only
    /// mapped into memory. So look again after some time.
    fn later(&self, ino: u64, state: &mut State) -> Outcome {
        if state.opens == 0 {
            self.enqueue(ino, state, (self.delay_after(state.rewrites) * 10).max(Duration::from_secs(1)));
        }
        Outcome::InUse
    }

    fn enqueue(&self, ino: u64, state: &mut State, delay: Duration) {
        let Ok(meta) = self.below(ino, state) else { return };
        if !meta.is_file()
            || meta.size <= policy::SMALL
            || meta.nlink != 1
            || self.layout(ino, state, &meta).ok() != Some(Layout::Plain)
            || self.is_checked(ino, &meta)
        {
            return;
        }
        // It must keep its path while it waits, even if the kernel forgets it
        self.tree.read().unwrap().pin(ino);
        if !self.queue.push(ino, Instant::now() + delay) {
            self.unpin(ino);
        }
    }

    fn unqueue(&self, ino: u64) {
        if self.queue.remove(ino) {
            self.unpin(ino);
        }
    }

    /// Must be called for each file that is taken from the queue.
    pub fn unpin(&self, ino: u64) {
        self.tree.write().unwrap().unpin(ino);
    }

    /// Compresses a file while somebody waits for it.
    pub fn compress(&self, ino: u64, go_on: &mut (dyn FnMut() -> bool + Send)) -> io::Result<Outcome> {
        self.compress_with(&self.urgent, ino, go_on)
    }

    /// Compresses a file that is not open, if that is worth it.
    ///
    /// `go_on` is called before each piece and may wait. The file can be used meanwhile.
    fn compress_with(
        &self,
        crew: &Crew,
        ino: u64,
        go_on: &mut (dyn FnMut() -> bool + Send),
    ) -> io::Result<Outcome> {
        let _place = crew.join();
        let node = self.node(ino)?;
        let (src, meta, checked, version) = {
            let mut state = node.state.lock().unwrap();
            if state.opens > 0 {
                return Ok(Outcome::InUse);
            }
            self.unqueue(ino);
            let meta = self.below(ino, &state)?;
            if !meta.is_file()
                || meta.size <= policy::SMALL
                || meta.nlink != 1
                || self.certain_layout(ino, &mut state, &meta)? != Layout::Plain
            {
                return Ok(Outcome::Skipped);
            }
            let checked = self.checked(ino);
            if checked.is_some_and(|entry| entry.is_current(meta.size, meta.mtime)) {
                return Ok(Outcome::NotWorthIt);
            }
            let src = self.open_below(ino, None, OFlags::RDONLY)?;
            if Claim::new(&src).is_none() {
                drop(src);
                return Ok(self.later(ino, &mut state));
            }
            (src, meta, checked, node.version.load(Ordering::Relaxed))
        };
        if Meta::of(&src)?.stamp() != meta.stamp() {
            return Ok(Outcome::Changed);
        }
        if !can_be_replaced(&src) {
            return Ok(Outcome::Skipped);
        }
        let samples = policy::Samples::read(&src, meta.size)?;
        let hash = samples.hash();
        let not_worth_it = || {
            let _state = node.state.lock().unwrap();
            if node.version.load(Ordering::Relaxed) != version {
                return Ok(Outcome::Changed);
            }
            self.list(ino, None, Some(Checked { size: meta.size, mtime: meta.mtime, hash }));
            Ok(Outcome::NotWorthIt)
        };
        if checked.is_some_and(|entry| entry.hash == hash) {
            // It was written again as it was
            return not_worth_it();
        }
        let limit = policy::limit(meta.size, meta.blocks * 512, self.options.min_saving);
        if limit == 0 || !samples.look_compressible(self.options.min_saving)? {
            return not_worth_it();
        }

        let mut temp = self.temp(ino)?;
        // Fails early if something cannot be kept. The times change again, so once more later.
        copy_metadata(&src, &temp.file)?;
        let mut go_on = || node.version.load(Ordering::Relaxed) == version && go_on();
        match format::pack(&src, &temp.file, self.options.level, limit, crew, &mut go_on)? {
            Packed::Done(_) => {}
            Packed::TooBig => return not_worth_it(),
            Packed::Stopped => return Ok(Outcome::Changed),
        }
        temp.file.sync_all()?;
        let reader = Reader::open(temp.file.try_clone()?)?.ok_or(io::ErrorKind::InvalidData)?;
        if !format::same_content(&src, &reader, crew, &mut go_on)? {
            if go_on() {
                log::error!("a compressed copy was not the same as the file and is thrown away");
            }
            return Ok(Outcome::Changed);
        }

        let mut state = node.state.lock().unwrap();
        if node.version.load(Ordering::Relaxed) != version {
            return Ok(Outcome::Changed);
        }
        if state.direct.is_some() {
            return Ok(Outcome::InUse);
        }
        copy_metadata(&src, &temp.file)?;
        // It may have been opened for reading meanwhile. Nobody else may use the file below, and
        // that means also not we ourselves a second time.
        let is_open = state.backing.take().is_some();
        let arrival = match self.swap(ino, &mut temp, meta.stamp(), Some(&src), true) {
            Ok(arrival) => arrival,
            Err(error) => {
                state.backing = is_open.then(|| Arc::new(Backing::plain(src)));
                return match error {
                    error if error.kind() == io::ErrorKind::WouldBlock => Ok(self.later(ino, &mut state)),
                    error if is(&error, &[Errno::STALE, Errno::NOENT, Errno::MLINK]) => Ok(Outcome::Changed),
                    error => Err(error),
                };
            }
        };
        state.known = None;
        state.backing = is_open.then(|| Arc::new(Backing::packed(reader)));
        self.list_compressed(ino, &mut state)?;
        drop(arrival);
        drop(state);
        self.tell(ino);
        Ok(Outcome::Compressed)
    }

    // Names

    fn child_path(&self, tree: &Tree<Node>, parent: u64, name: &OsStr) -> io::Result<PathBuf> {
        if self.lower.is_hidden(name) {
            return Err(Errno::PERM.into());
        }
        Ok(tree.path(parent).ok_or(Errno::NOENT)?.join(name))
    }

    /// Finds a name. The kernel must forget the inode as often as this succeeded.
    pub fn lookup(&self, parent: u64, name: &OsStr) -> io::Result<(u64, Meta)> {
        if self.lower.is_hidden(name) {
            return Err(Errno::NOENT.into());
        }
        // The kernel lets nobody change this name meanwhile, only folders above it
        let meta = self.by_path(parent, |folder| self.lower.stat(&folder.join(name)))?;
        let (ino, node) = self.add(parent, name, meta)?;
        let result = lock(&node).and_then(|mut state| self.stat_locked(ino, &mut state));
        if result.is_err() {
            self.forget(ino, 1);
        }
        Ok((ino, result?))
    }

    fn add(&self, parent: u64, name: &OsStr, meta: Meta) -> io::Result<(u64, Arc<Node>)> {
        let id = Id { dev: meta.dev, ino: meta.ino, linked: meta.nlink > 1 && !meta.is_dir(), dir: meta.is_dir() };
        let mut tree = self.tree.write().unwrap();
        let folder = tree.path(parent).ok_or(Errno::NOENT)?;
        let same_file = |known: &OsStr| {
            self.lower.stat(&folder.join(known)).is_ok_and(|other| (other.dev, other.ino) == (meta.dev, meta.ino))
        };
        Ok(tree.lookup(parent, name, id, &same_file, Node::default))
    }

    /// Something that was just made is what we made it, no need to look at it again.
    fn add_new(&self, parent: u64, name: &OsStr, meta: Meta) -> io::Result<(u64, Meta)> {
        Ok((self.add(parent, name, meta)?.0, meta))
    }

    pub fn forget(&self, ino: u64, lookups: u64) {
        self.tree.write().unwrap().forget(ino, lookups);
    }

    pub fn parent(&self, ino: u64) -> u64 {
        self.tree.read().unwrap().name(ino).map_or(ROOT, |(parent, _)| parent)
    }

    pub fn entries(&self, ino: u64) -> io::Result<Vec<Entry>> {
        let names = self.by_path(ino, |folder| {
            let mut names = self.lower.list(folder)?;
            names.retain(|(name, _)| !self.lower.is_hidden(name));
            // Not every filesystem tells the type here
            for (name, kind) in names.iter_mut().filter(|(_, kind)| *kind == FileType::Unknown) {
                *kind = self.lower.stat(&folder.join(name)).map_or(FileType::Unknown, |meta| meta.kind());
            }
            names.retain(|(_, kind)| *kind != FileType::Unknown);
            Ok(names)
        })?;
        let tree = self.tree.read().unwrap();
        Ok(names.into_iter().map(|(name, kind)| (tree.child(ino, &name), kind, name)).collect())
    }

    pub fn read_link(&self, ino: u64) -> io::Result<Vec<u8>> {
        self.by_path(ino, |path| Ok(rfs::readlinkat(self.lower.root(), path, Vec::new())?.into_bytes()))
    }

    /// Creates something with `make`, and gives it to its owner.
    fn make(
        &self,
        parent: u64,
        name: &OsStr,
        owner: Owner,
        make: impl FnOnce(&Path) -> io::Result<Option<File>>,
    ) -> io::Result<(Meta, Option<File>)> {
        let tree = self.tree.read().unwrap();
        let path = self.child_path(&tree, parent, name)?;
        let file = make(&path)?;
        if rustix::process::geteuid().is_root() {
            self.give(&path, owner)?;
        }
        self.edit_lists(&tree, parent, |lists| set_entry(lists, name, (None, None)));
        Ok((self.lower.stat(&path)?, file))
    }

    fn give(&self, path: &Path, owner: Owner) -> io::Result<()> {
        let made = self.lower.stat(path)?;
        let folder = self.lower.stat(parent(path))?;
        // A folder with this bit passes its group on, the filesystem below did that already
        let gid = if folder.mode & Mode::SGID.bits() != 0 { made.gid } else { owner.gid };
        if (made.uid, made.gid) != (owner.uid, gid) {
            let (uid, gid) = (rfs::Uid::from_raw(owner.uid), rfs::Gid::from_raw(gid));
            match rfs::chownat(self.lower.root(), path, Some(uid), Some(gid), AtFlags::SYMLINK_NOFOLLOW) {
                // Root may do that, so it is the filesystem that has no owners, like vfat
                Err(Errno::PERM) if rustix::process::geteuid().is_root() => return Ok(()),
                result => result?,
            }
            if made.kind() != FileType::Symlink && made.mode & 0o6000 != 0 {
                rfs::chmodat(self.lower.root(), path, Mode::from_raw_mode(made.mode & 0o7777), AtFlags::empty())?;
            }
        }
        Ok(())
    }

    /// Creates a file and opens it.
    pub fn create(&self, parent: u64, name: &OsStr, how: Creation, owner: Owner) -> io::Result<(u64, Meta)> {
        self.create_with(parent, name, how, owner, &|_| None).map(|(ino, meta, _)| (ino, meta))
    }

    /// For `direct` see `open_with`.
    pub fn create_with(
        &self,
        parent: u64,
        name: &OsStr,
        how: Creation,
        owner: Owner,
        direct: &dyn Fn(&File) -> Option<Direct>,
    ) -> io::Result<(u64, Meta, Opened)> {
        let made = self.make(parent, name, owner, |path| {
            let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
            Ok(Some(rfs::openat(self.lower.root(), path, flags, Mode::from_raw_mode(how.mode))?.into()))
        });
        let (meta, file) = match made {
            Err(error) if !how.exclusive && is(&error, &[Errno::EXIST]) => {
                let (ino, meta) = self.lookup(parent, name)?;
                return match self.open_with(ino, how.write, how.truncate, direct) {
                    Ok(opened) if how.truncate => Ok((ino, self.stat(ino)?, opened)),
                    Ok(opened) => Ok((ino, meta, opened)),
                    Err(error) => {
                        self.forget(ino, 1);
                        Err(error)
                    }
                };
            }
            made => made?,
        };
        let (ino, node) = self.add(parent, name, meta)?;
        let mut state = node.state.lock().unwrap();
        state.known = None;
        state.backing =
            file.map(|file| Arc::new(Backing { data: Data::Plain(file), read: true, write: true }));
        let opened = self.opened(ino, &mut state, how.write, direct);
        Ok((ino, meta, opened))
    }

    pub fn make_node(
        &self,
        parent: u64,
        name: &OsStr,
        kind: FileType,
        mode: u32,
        dev: u64,
        owner: Owner,
    ) -> io::Result<(u64, Meta)> {
        let (meta, _) = self.make(parent, name, owner, |path| {
            rfs::mknodat(self.lower.root(), path, kind, Mode::from_raw_mode(mode), dev)?;
            Ok(None)
        })?;
        self.add_new(parent, name, meta)
    }

    pub fn make_dir(&self, parent: u64, name: &OsStr, mode: u32, owner: Owner) -> io::Result<(u64, Meta)> {
        let (meta, _) = self.make(parent, name, owner, |path| {
            rfs::mkdirat(self.lower.root(), path, Mode::from_raw_mode(mode))?;
            Ok(None)
        })?;
        let (ino, node) = self.add(parent, name, meta)?;
        // Nothing is in it, so we know everything. That is saved when there is time.
        *node.lists.lock().unwrap() =
            Some(Lists { index: Index { complete: true, ..Index::default() }, promised: false, arriving: 0 });
        if self.unsure.lock().unwrap().insert(ino) {
            self.tree.read().unwrap().pin(ino);
        }
        Ok((ino, meta))
    }

    pub fn make_symlink(&self, parent: u64, name: &OsStr, target: &Path, owner: Owner) -> io::Result<(u64, Meta)> {
        let (meta, _) = self.make(parent, name, owner, |path| {
            rfs::symlinkat(target, self.lower.root(), path)?;
            Ok(None)
        })?;
        self.add_new(parent, name, meta)
    }

    /// Files with several names stay plain: a swap would separate the names.
    pub fn link(&self, ino: u64, parent: u64, name: &OsStr) -> io::Result<(u64, Meta)> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        self.make_plain(ino, &node, &mut state, false)?;
        if state.opens == 0 {
            state.backing = None;
        }
        {
            let mut tree = self.tree.write().unwrap();
            let path = tree.path(ino).ok_or(Errno::NOENT)?;
            let new_path = self.child_path(&tree, parent, name)?;
            rfs::linkat(self.lower.root(), &path, self.lower.root(), &new_path, AtFlags::empty())?;
            let meta = self.lower.stat(&new_path)?;
            self.edit_lists(&tree, parent, |lists| set_entry(lists, name, (None, None)));
            tree.link(ino, parent, name, Id { dev: meta.dev, ino: meta.ino, linked: true, dir: false });
        }
        self.stat_locked(ino, &mut state).map(|meta| (ino, meta))
    }

    pub fn unlink(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        let mut tree = self.tree.write().unwrap();
        rfs::unlinkat(self.lower.root(), self.child_path(&tree, parent, name)?, AtFlags::empty())?;
        let known = tree.known_name(parent, name);
        self.edit_lists(&tree, parent, |lists| set_entry(lists, &known, (None, None)));
        tree.unlink(parent, name);
        Ok(())
    }

    /// Our lists do not count as content of a folder. Call with the tree locked for writing.
    fn clear_folder(&self, tree: &Tree<Node>, parent: u64, name: &OsStr, path: &Path) -> io::Result<()> {
        // A folder with content stays, and then its lists are still needed
        if self.lower.remove_hidden_if_alone(path)?
            && let Some(node) = tree.child(parent, name).and_then(|ino| tree.get(ino))
        {
            *node.lists.lock().unwrap() = None;
        }
        Ok(())
    }

    pub fn remove_dir(&self, parent: u64, name: &OsStr) -> io::Result<()> {
        let mut tree = self.tree.write().unwrap();
        let path = self.child_path(&tree, parent, name)?;
        self.clear_folder(&tree, parent, name, &path)?;
        rfs::unlinkat(self.lower.root(), &path, AtFlags::REMOVEDIR)?;
        tree.unlink(parent, name);
        Ok(())
    }

    pub fn rename(
        &self,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> io::Result<()> {
        if !(flags - RenameFlags::NOREPLACE - RenameFlags::EXCHANGE).is_empty() {
            return Err(Errno::INVAL.into());
        }
        let mut tree = self.tree.write().unwrap();
        let from = self.child_path(&tree, parent, name)?;
        let to = self.child_path(&tree, new_parent, new_name)?;
        let source = self.lower.stat(&from)?;
        if let Ok(target) = self.lower.stat(&to)
            && flags.is_empty()
        {
            if source.nlink > 1 && !source.is_dir() && (source.dev, source.ino) == (target.dev, target.ino) {
                // Two names of one file: POSIX says that nothing happens
                return Ok(());
            }
            if source.is_dir() && target.is_dir() {
                self.clear_folder(&tree, new_parent, new_name, &to)?;
            }
        }
        let packed = self.entry_for(&tree, parent, name, &from, &source)?;
        let _arrival = packed.map(|_| self.announce(&tree, new_parent)).transpose()?;
        let exchange = flags.contains(RenameFlags::EXCHANGE);
        let packed_back = match self.lower.stat(&to) {
            Ok(target) if exchange => self.entry_for(&tree, new_parent, new_name, &to, &target)?,
            _ => None,
        };
        let _arrival_back = packed_back.map(|_| self.announce(&tree, parent)).transpose()?;
        if flags.is_empty() {
            rfs::renameat(self.lower.root(), &from, self.lower.root(), &to)?;
        } else {
            rfs::renameat_with(self.lower.root(), &from, self.lower.root(), &to, flags)?;
        }

        let old = tree.known_name(parent, name);
        let new = tree.known_name(new_parent, new_name);
        let moved = self.take_entry(&tree, parent, &old);
        let other = self.take_entry(&tree, new_parent, &new);
        self.edit_lists(&tree, new_parent, |lists| set_entry(lists, new_name, (packed, moved.1)));
        if exchange {
            self.edit_lists(&tree, parent, |lists| set_entry(lists, name, (packed_back, other.1)));
            tree.exchange(parent, name, new_parent, new_name);
        } else {
            tree.rename(parent, name, new_parent, new_name);
        }
        Ok(())
    }

    fn take_entry(&self, tree: &Tree<Node>, folder: u64, name: &OsStr) -> ListEntry {
        let mut entry = (None, None);
        self.edit_lists(tree, folder, |lists| {
            entry = (lists.compressed.remove(name), lists.checked.remove(name));
            entry != (None, None)
        });
        entry
    }

    // Metadata

    /// Calls `by_path`, or `by_file` for deleted files.
    fn change(
        &self,
        ino: u64,
        state: &State,
        by_path: impl FnOnce(&Path) -> rustix::io::Result<()>,
        by_file: impl FnOnce(&File) -> rustix::io::Result<()>,
    ) -> io::Result<()> {
        let tree = self.tree.read().unwrap();
        match (tree.path(ino), &state.backing) {
            (Some(path), _) => Ok(by_path(&path)?),
            (None, Some(backing)) => Ok(by_file(backing.file())?),
            (None, None) => Err(stale()),
        }
    }

    pub fn set_mode(&self, ino: u64, mode: u32) -> io::Result<()> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        if mode & 0o400 == 0 && !rustix::process::geteuid().is_root() {
            // We could not read the header any more
            self.make_plain(ino, &node, &mut state, false)?;
            if state.opens == 0 {
                state.backing = None;
            }
        }
        let mode = Mode::from_raw_mode(mode);
        self.change(
            ino,
            &state,
            |path| rfs::chmodat(self.lower.root(), path, mode, AtFlags::empty()),
            |file| rfs::fchmod(file, mode),
        )
    }

    pub fn set_owner(&self, ino: u64, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
        let node = self.node(ino)?;
        let state = lock(&node)?;
        let (uid, gid) = (uid.map(rfs::Uid::from_raw), gid.map(rfs::Gid::from_raw));
        self.change(
            ino,
            &state,
            |path| rfs::chownat(self.lower.root(), path, uid, gid, AtFlags::SYMLINK_NOFOLLOW),
            |file| rfs::fchown(file, uid, gid),
        )
    }

    pub fn set_times(&self, ino: u64, times: &Timestamps) -> io::Result<()> {
        let node = self.node(ino)?;
        let mut state = lock(&node)?;
        let before = self.below(ino, &state)?;
        let checked = self.checked(ino).filter(|entry| entry.is_current(before.size, before.mtime));
        let layout = self.layout(ino, &mut state, &before)?;
        self.change(
            ino,
            &state,
            |path| rfs::utimensat(self.lower.root(), path, times, AtFlags::SYMLINK_NOFOLLOW),
            |file| rfs::futimens(file, times),
        )?;
        // The content is the same, so the lists stay right
        if checked.is_some() || layout != Layout::Plain {
            let after = self.below(ino, &state)?;
            state.known = Some(Known { stamp: after.stamp(), layout, seen: false });
            match layout {
                Layout::Packed(_) => self.list_compressed(ino, &mut state)?,
                Layout::Plain => {
                    self.list(ino, None, checked.map(|entry| Checked { size: after.size, mtime: after.mtime, ..entry }));
                }
            }
        }
        Ok(())
    }

    fn at_path<T>(&self, ino: u64, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
        let node = self.node(ino)?;
        // Not while the file is being swapped
        let _state = lock(&node)?;
        let tree = self.tree.read().unwrap();
        f(&tree.path(ino).ok_or_else(stale)?)
    }

    pub fn get_xattr(&self, ino: u64, name: &OsStr) -> io::Result<Vec<u8>> {
        self.at_path(ino, |path| self.lower.get_xattr(path, name))
    }

    pub fn list_xattrs(&self, ino: u64) -> io::Result<Vec<u8>> {
        self.at_path(ino, |path| self.lower.list_xattrs(path))
    }

    pub fn set_xattr(&self, ino: u64, name: &OsStr, value: &[u8], flags: u32) -> io::Result<()> {
        self.at_path(ino, |path| self.lower.set_xattr(path, name, value, flags))
    }

    pub fn remove_xattr(&self, ino: u64, name: &OsStr) -> io::Result<()> {
        self.at_path(ino, |path| self.lower.remove_xattr(path, name))
    }

    pub fn sync_folder(&self, ino: u64) -> io::Result<()> {
        let tree = self.tree.read().unwrap();
        self.lower.sync_folder(&tree.path(ino).ok_or(Errno::NOENT)?)
    }
}

type ListEntry = (Option<Compressed>, Option<Checked>);

/// Puts a file on one of the lists or takes it off. Returns whether something changed.
fn set_entry(lists: &mut Index, name: &OsStr, (compressed, checked): ListEntry) -> bool {
    let old = (
        match compressed {
            Some(entry) => lists.compressed.insert(name.to_owned(), entry),
            None => lists.compressed.remove(name),
        },
        match checked {
            Some(entry) => lists.checked.insert(name.to_owned(), entry),
            None => lists.checked.remove(name),
        },
    );
    old != (compressed, checked)
}

/// `None` means now.
pub fn times(access: Option<(i64, u32)>, modification: Option<(i64, u32)>) -> Timestamps {
    let time = |time: Option<(i64, u32)>| match time {
        Some((seconds, nanos)) => Timespec { tv_sec: seconds, tv_nsec: nanos as _ },
        None => Timespec { tv_sec: 0, tv_nsec: rfs::UTIME_NOW },
    };
    Timestamps { last_access: time(access), last_modification: time(modification) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{open_again, test_dir};
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tempfile::TempDir;

    struct Mount {
        dir: TempDir,
        engine: Engine,
    }

    fn options() -> Options {
        Options { level: 3, min_saving: 0.3, delay: Duration::from_secs(5), recheck: false, threads: 3 }
    }

    fn mount(dir: TempDir) -> Mount {
        let engine = Engine::new(open_again(dir.path()), options());
        Mount { dir, engine }
    }

    fn new() -> Mount {
        mount(test_dir())
    }

    fn text(len: usize) -> Vec<u8> {
        let mut out: Vec<u8> = (0..).map(|i: u32| format!("line {i}\n")).take(len / 7 + 1).collect::<String>().into();
        out.truncate(len);
        out
    }

    fn random(len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        File::open("/dev/urandom").unwrap().read_exact(&mut out).unwrap();
        out
    }

    fn me() -> Owner {
        Owner { uid: rustix::process::getuid().as_raw(), gid: rustix::process::getgid().as_raw() }
    }

    impl Mount {
        /// Stops and starts again, as after a clean unmount
        fn again(self) -> Mount {
            self.engine.save_lists();
            let Mount { dir, engine } = self;
            drop(engine);
            mount(dir)
        }

        /// Starts again without having saved anything
        fn after_crash(self) -> Mount {
            let Mount { dir, engine } = self;
            drop(engine);
            mount(dir)
        }

        fn put(&self, name: &str, content: &[u8]) -> u64 {
            let how = Creation { mode: 0o644, write: true, exclusive: true, truncate: false };
            let (ino, _) = self.engine.create(ROOT, name.as_ref(), how, me()).unwrap();
            self.engine.write(ino, content, 0).unwrap();
            self.engine.close(ino, true).unwrap();
            ino
        }

        fn find(&self, name: &str) -> u64 {
            self.engine.lookup(ROOT, name.as_ref()).unwrap().0
        }

        fn read_open(&self, ino: u64) -> Vec<u8> {
            let size = self.engine.stat(ino).unwrap().size;
            let mut out = vec![0; size as usize + 10];
            let n = self.engine.read(ino, &mut out, 0).unwrap();
            assert_eq!(n as u64, size);
            out.truncate(n);
            out
        }

        fn get(&self, ino: u64) -> Vec<u8> {
            self.engine.open(ino, false, false).unwrap();
            let out = self.read_open(ino);
            self.engine.close(ino, false).unwrap();
            out
        }

        fn raw(&self, name: &str) -> Vec<u8> {
            fs::read(self.dir.path().join(name)).unwrap()
        }

        fn compress(&self, ino: u64) -> Outcome {
            self.compress_in_pieces(ino).0
        }

        /// Also tells how many pieces it took
        fn compress_in_pieces(&self, ino: u64) -> (Outcome, usize) {
            // Another test that starts a program right now holds copies of our open files until exec
            for _ in 0..20 {
                let mut pieces = 0;
                let count = &mut || {
                    pieces += 1;
                    true
                };
                match self.engine.compress(ino, count).unwrap() {
                    Outcome::InUse => std::thread::sleep(Duration::from_millis(5)),
                    outcome => return (outcome, pieces),
                }
            }
            (Outcome::InUse, 0)
        }

        fn is_compressed(&self, name: &str) -> bool {
            format::logical_size(&File::open(self.dir.path().join(name)).unwrap()).unwrap().is_some()
        }

        /// A compressed file with this content
        fn put_compressed(&self, name: &str, content: &[u8]) -> u64 {
            let ino = self.put(name, content);
            assert_eq!(self.compress(ino), Outcome::Compressed);
            ino
        }

        fn list(&self, list: &str) -> Vec<String> {
            self.engine.save_lists();
            let path = self.dir.path().join(".squzefs").join(list);
            let text = fs::read_to_string(path).unwrap_or_default();
            let lines = text.lines().filter(|line| !line.starts_with('#'));
            lines.map(|line| line.rsplit('\t').next().unwrap().to_string()).collect()
        }

        /// What the worker does when there is time
        fn settle(&self) {
            self.engine.check_folders(&mut || true);
            self.engine.save_lists();
        }

        /// Whether the saved list of a folder says that it is complete
        fn is_complete(&self, folder: &str) -> bool {
            Index::load(&self.engine.lower, Path::new(folder)).complete
        }

        fn supports_permissions(&self) -> bool {
            let path = self.dir.path().join("permission-probe");
            fs::write(&path, "").unwrap();
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            let private = fs::metadata(&path).unwrap().mode() & 0o777 == 0o600;
            fs::remove_file(path).unwrap();
            private || skip("no permissions here")
        }

        fn supports_links(&self) -> bool {
            let path = self.dir.path().join("link-probe");
            fs::write(&path, "").unwrap();
            let ok = fs::hard_link(&path, self.dir.path().join("link-probe-2")).is_ok();
            let _ = fs::remove_file(self.dir.path().join("link-probe-2"));
            fs::remove_file(path).unwrap();
            ok || skip("no hard links here")
        }
    }

    fn skip(why: &str) -> bool {
        eprintln!("skipped: {why}");
        false
    }

    #[test]
    fn compress_then_read() {
        let m = new();
        let content = text(500_000);
        let ino = m.put("file", &content);
        assert!(m.raw("file") == content, "written as it is");
        assert_eq!(m.compress(ino), Outcome::Compressed);
        assert!(m.is_compressed("file"));
        assert!(m.raw("file").len() < 250_000);
        assert!(m.get(ino) == content);
        assert_eq!(m.compress(ino), Outcome::Skipped, "already done");
    }

    #[test]
    fn stat_shows_the_original() {
        let m = new();
        let ino = m.put("file", &text(500_000));
        let before = m.engine.stat(ino).unwrap();
        m.compress(ino);
        let after = m.engine.stat(ino).unwrap();
        assert_eq!((after.size, after.mtime, after.mode), (500_000, before.mtime, before.mode));
        assert!(after.blocks < before.blocks || before.blocks == 0);
        let m = m.again();
        assert_eq!(m.engine.lookup(ROOT, "file".as_ref()).unwrap().1.size, 500_000);
    }

    #[test]
    fn write_unpacks() {
        let m = new();
        let mut content = text(500_000);
        let ino = m.put_compressed("file", &content);
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, b"HELLO", 200_000).unwrap();
        content[200_000..200_005].copy_from_slice(b"HELLO");
        assert!(m.read_open(ino) == content);
        m.engine.close(ino, true).unwrap();
        assert!(!m.is_compressed("file"));
        assert!(m.raw("file") == content);
        assert!(m.get(ino) == content);
        assert_eq!(m.compress(ino), Outcome::Compressed);
        assert!(m.get(ino) == content);
    }

    #[test]
    fn truncating_open_replaces() {
        let m = new();
        let ino = m.put_compressed("file", &text(500_000));
        m.engine.open(ino, true, true).unwrap();
        assert_eq!(m.engine.stat(ino).unwrap().size, 0);
        m.engine.write(ino, b"new", 0).unwrap();
        m.engine.close(ino, true).unwrap();
        assert_eq!(m.raw("file"), b"new");
        assert_eq!(m.get(ino), b"new");
    }

    #[test]
    fn truncating_a_closed_file() {
        let m = new();
        let content = text(500_000);
        let ino = m.put_compressed("file", &content);
        m.engine.truncate(ino, 300_000).unwrap();
        assert!(m.get(ino) == content[..300_000]);
        m.compress(ino);
        m.engine.truncate(ino, 300_005).unwrap();
        assert!(m.get(ino) == [&content[..300_000], &[0; 5]].concat());
        m.compress(ino);
        m.engine.truncate(ino, 0).unwrap();
        assert_eq!(m.raw("file"), b"");
    }

    #[test]
    fn open_reader_sees_later_write() {
        let m = new();
        let mut content = text(500_000);
        let ino = m.put_compressed("file", &content);
        m.engine.open(ino, false, false).unwrap();
        assert!(m.read_open(ino) == content);
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, b"HELLO", 0).unwrap();
        m.engine.close(ino, true).unwrap();
        content[..5].copy_from_slice(b"HELLO");
        assert!(m.read_open(ino) == content);
        assert_eq!(m.compress(ino), Outcome::InUse);
        m.engine.close(ino, false).unwrap();
        assert_eq!(m.compress(ino), Outcome::Compressed);
    }

    #[test]
    fn write_during_compression_wins() {
        let m = new();
        let ino = m.put("file", &text(500_000));
        let mut calls = 0;
        let outcome = m.engine.compress(ino, &mut || {
            calls += 1;
            if calls == 2 {
                m.engine.open(ino, true, false).unwrap();
                m.engine.write(ino, b"HELLO", 0).unwrap();
                m.engine.close(ino, true).unwrap();
            }
            true
        });
        assert_eq!(outcome.unwrap(), Outcome::Changed);
        assert!(calls < 5, "goes on for nothing");
        assert_eq!(m.get(ino)[..8], *b"HELLO0\nl");
        assert_eq!(m.compress(ino), Outcome::Compressed);
        assert_eq!(m.get(ino)[..8], *b"HELLO0\nl");
    }

    #[test]
    fn reader_during_compression_does_not_mind() {
        let m = new();
        let mut content = text(500_000);
        let ino = m.put("file", &content);
        let mut calls = 0;
        let outcome = m.engine.compress(ino, &mut || {
            calls += 1;
            if calls == 2 {
                m.engine.open(ino, false, false).unwrap();
            }
            true
        });
        assert_eq!(outcome.unwrap(), Outcome::Compressed);
        assert!(m.read_open(ino) == content);
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, b"HELLO", 0).unwrap();
        content[..5].copy_from_slice(b"HELLO");
        assert!(m.read_open(ino) == content);
        m.engine.close(ino, true).unwrap();
        m.engine.close(ino, false).unwrap();
        assert!(m.get(ino) == content);
    }

    /// Runs `action` when compressing begins
    fn once(action: &(dyn Fn() + Sync)) -> impl FnMut() -> bool {
        let mut left = Some(());
        move || {
            if left.take().is_some() {
                action();
            }
            true
        }
    }

    #[test]
    fn rename_and_delete_during_compression() {
        let m = new();
        let content = text(500_000);
        let (a, b) = (m.put("a", &content), m.put("b", &content));
        let rename = || m.engine.rename(ROOT, "a".as_ref(), ROOT, "c".as_ref(), RenameFlags::empty()).unwrap();
        m.engine.compress(a, &mut once(&rename)).unwrap();
        assert!(!m.dir.path().join("a").exists());
        assert!(m.get(a) == content);
        let delete = || m.engine.unlink(ROOT, "b".as_ref()).unwrap();
        let _ = m.engine.compress(b, &mut once(&delete));
        assert!(!m.dir.path().join("b").exists());
    }

    #[test]
    fn file_that_looks_compressed_is_kept() {
        let m = new();
        m.put_compressed("file", &text(500_000));
        let copy = m.raw("file");
        let ino = m.put("copy", &copy);
        assert!(m.get(ino) == copy);
        let m = m.after_crash();
        let ino = m.find("copy");
        assert!(m.get(ino) == copy, "a program gets back what it wrote");
        m.engine.truncate(ino, 1000).unwrap();
        let m = m.after_crash();
        assert!(m.get(m.find("copy")) == copy[..1000]);
    }

    #[test]
    fn chmod_unreadable_keeps_size() {
        let m = new();
        if !m.supports_permissions() {
            return;
        }
        let content = text(500_000);
        let ino = m.put_compressed("file", &content);
        m.engine.set_mode(ino, 0o000).unwrap();
        assert_eq!(m.engine.stat(ino).unwrap().size, 500_000);
        let m = m.after_crash();
        let ino = m.find("file");
        assert_eq!(m.engine.stat(ino).unwrap().size, 500_000);
        m.engine.set_mode(ino, 0o600).unwrap();
        assert!(m.get(ino) == content);
    }

    #[test]
    fn read_only_directory_can_still_be_written() {
        let m = new();
        if !m.supports_permissions() {
            return;
        }
        let mut content = text(500_000);
        let ino = m.put_compressed("file", &content);
        fs::set_permissions(m.dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let result = m.engine.open(ino, true, false);
        fs::set_permissions(m.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        m.engine.write(ino, b"HELLO", 0).unwrap();
        m.engine.close(ino, true).unwrap();
        content[..5].copy_from_slice(b"HELLO");
        assert!(m.get(ino) == content);
        assert!(m.raw("file") == content);
    }

    #[test]
    fn hard_link_unpacks_first() {
        let m = new();
        if !m.supports_links() {
            return;
        }
        let content = text(500_000);
        let ino = m.put_compressed("file", &content);
        let (linked, meta) = m.engine.link(ino, ROOT, "link".as_ref()).unwrap();
        assert_eq!((linked, meta.nlink, meta.size), (ino, 2, 500_000));
        assert!(m.raw("file") == content);
        assert_eq!(m.compress(ino), Outcome::Skipped);
        m.engine.unlink(ROOT, "file".as_ref()).unwrap();
        assert_eq!(m.compress(ino), Outcome::Compressed);
        assert!(m.is_compressed("link"));
        assert!(m.get(ino) == content);
    }

    #[test]
    fn compressed_file_linked_from_outside() {
        let m = new();
        if !m.supports_links() {
            return;
        }
        let mut content = text(500_000);
        m.put_compressed("file", &content);
        let m = m.again();
        fs::hard_link(m.dir.path().join("file"), m.dir.path().join("link")).unwrap();
        let ino = m.find("file");
        assert_eq!(m.find("link"), ino);
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, b"HELLO", 0).unwrap();
        m.engine.close(ino, true).unwrap();
        content[..5].copy_from_slice(b"HELLO");
        assert!(m.raw("file") == content);
        assert!(m.raw("link") == content, "still the same file");
    }

    #[test]
    fn reader_from_before_the_file_was_rewritten_in_place() {
        let m = new();
        if !m.supports_links() {
            return;
        }
        let content = text(10 * format::CHUNK);
        let ino = m.put_compressed("file", &content);
        fs::hard_link(m.dir.path().join("file"), m.dir.path().join("made outside")).unwrap();
        m.engine.open(ino, false, false).unwrap();
        // This is as far as a program came that reads
        let mut backing = m.engine.backing(ino).unwrap();
        m.engine.open(ino, true, false).unwrap();
        let (mut buf, at) = ([0; 1000], 5 * format::CHUNK);
        let Data::Packed(reader) = &backing.data else { panic!("it was compressed") };
        assert!(reader.read_at(&mut buf, at as u64).is_err(), "the pieces are gone");
        assert_eq!(m.engine.read_from(ino, &mut backing, &mut buf, at as u64).unwrap(), buf.len());
        assert!(buf[..] == content[at..][..buf.len()]);
    }

    #[test]
    fn reading_goes_on_while_a_file_is_rewritten_in_place() {
        // More pieces than are remembered, so that each read needs the file below
        let content = text(100 * format::CHUNK);
        for _ in 0..3 {
            let m = new();
            if !m.supports_links() {
                return;
            }
            let ino = m.put_compressed("file", &content);
            fs::hard_link(m.dir.path().join("file"), m.dir.path().join("made outside")).unwrap();
            m.engine.open(ino, false, false).unwrap();
            let done = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| {
                for start in 0..3 {
                    let (m, done, content) = (&m, &done, &content);
                    scope.spawn(move || {
                        let mut buf = [0; 1000];
                        for i in (start * 30..).take_while(|_| !done.load(Ordering::Relaxed)) {
                            let at = i % 100 * format::CHUNK;
                            assert_eq!(m.engine.read(ino, &mut buf, at as u64).unwrap(), buf.len());
                            assert!(buf[..] == content[at..][..buf.len()]);
                        }
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
                let opened = m.engine.open(ino, true, false);
                std::thread::sleep(Duration::from_millis(5));
                done.store(true, Ordering::Relaxed);
                opened.unwrap();
            });
        }
    }

    #[test]
    fn other_name_is_read_after_rewriting_in_place() {
        let m = new();
        if !m.supports_links() {
            return;
        }
        let content = text(100 * format::CHUNK);
        let ino = m.put_compressed("file", &content);
        fs::hard_link(m.dir.path().join("file"), m.dir.path().join("made outside")).unwrap();
        // Nobody looked up the first name since then, so we do not know that it is the same file
        let other = m.find("made outside");
        assert_ne!(ino, other);
        m.engine.open(other, false, false).unwrap();
        m.engine.open(ino, true, false).unwrap();
        for piece in [99, 0, 50] {
            let mut buf = [0; 1000];
            let at = piece * format::CHUNK;
            assert_eq!(m.engine.read(other, &mut buf, at as u64).unwrap(), buf.len());
            assert!(buf[..] == content[at..][..buf.len()]);
        }
        let hidden = m.dir.path().join(".squzefs");
        let names = fs::read_dir(hidden).unwrap().map(|entry| entry.unwrap().file_name());
        assert_eq!(names.filter(|name| name != "compressed" && name != "checked").count(), 0, "nothing is left over");
    }

    /// Needs a small disk for itself, see any-fs.sh.
    #[test]
    #[ignore = "fills the disk"]
    fn full_disk_does_not_destroy_a_file() {
        let content = text(100 * format::CHUNK);
        let len = content.len() as u64;
        // So much is free when the temporary file is there as well
        for room in [0, len / 4, len / 2, len - (1 << 20), len - (1 << 19), len, 2 * len] {
            let m = new();
            if !m.supports_links() {
                return;
            }
            m.put_compressed("file", &content);
            fs::hard_link(m.dir.path().join("file"), m.dir.path().join("made outside")).unwrap();
            let m = m.again();
            let ino = m.find("file");
            let time = fs::metadata(m.dir.path().join("file")).unwrap().modified().unwrap();
            let filler = File::create(m.dir.path().join("filler")).unwrap();
            let start = Instant::now();
            loop {
                // What was just deleted counts as free, but btrfs gives it back only when all is written
                rfs::syncfs(&filler).unwrap();
                let disk = rfs::statvfs(m.dir.path()).unwrap();
                let free = disk.f_bavail * disk.f_frsize;
                assert!(free < 2 << 30, "this disk is too large to be filled");
                match rfs::fallocate(&filler, rfs::FallocateFlags::empty(), 0, free - len - room) {
                    Err(Errno::NOSPC) if start.elapsed().as_secs() < 10 => {
                        filler.set_len(0).unwrap();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    result => break result.unwrap(),
                }
            }
            filler.sync_all().unwrap();

            let opened = m.engine.open(ino, true, false);
            fs::remove_file(m.dir.path().join("filler")).unwrap();
            assert_eq!(fs::metadata(m.dir.path().join("file")).unwrap().modified().unwrap(), time);
            let m = m.after_crash();
            let ino = m.find("file");
            let hidden = fs::read_dir(m.dir.path().join(".squzefs")).unwrap().map(|entry| entry.unwrap().path());
            let saved: Vec<_> = hidden.filter(|path| path.to_string_lossy().contains("saved-")).collect();
            println!("room for {room} of {len}: {:?}, saved: {}", opened.as_ref().err(), saved.len());
            match &saved[..] {
                [] => assert!(m.get(ino) == content),
                [saved] => {
                    assert!(opened.is_err());
                    assert!(fs::read(saved).unwrap() == content);
                    assert!(m.engine.open(ino, false, false).is_err(), "an error and not a mix");
                }
                _ => panic!("{saved:?}"),
            }
        }
    }

    fn waits<T>(result: io::Result<T>) -> bool {
        result.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    }

    #[test]
    fn quick_work_changes_nothing_if_it_would_wait() {
        let m = new();
        let content = text(500_000);
        let ino = m.put_compressed("file", &content);
        assert!(waits(quickly(|| m.engine.open(ino, true, false))));
        assert!(waits(quickly(|| m.engine.open(ino, false, true))));
        assert!(waits(quickly(|| m.engine.truncate(ino, 10))));
        assert!(waits(quickly(|| m.engine.link(ino, ROOT, "other".as_ref()))));
        assert!(m.is_compressed("file"));
        assert!(m.engine.lookup(ROOT, "other".as_ref()).is_err());
        assert!(m.get(ino) == content);
        // Reading a compressed file waits only the first time
        quickly(|| m.engine.open(ino, false, false)).unwrap();
        let mut buf = vec![0; 1000];
        let at = format::CHUNK as u64;
        let first = quickly(|| m.engine.read(ino, &mut buf, at));
        assert!(waits(first));
        assert_eq!(m.engine.read(ino, &mut buf, at).unwrap(), 1000);
        assert_eq!(quickly(|| m.engine.read(ino, &mut buf, at)).unwrap(), 1000);
        assert!(buf[..] == content[at as usize..][..1000]);
        quickly(|| m.engine.close(ino, false)).unwrap();
        assert!(m.is_compressed("file"));
    }

    #[test]
    fn quick_work_does_not_wait_for_a_busy_file() {
        let m = new();
        let ino = m.put("file", b"abc");
        let node = m.engine.node(ino).unwrap();
        let busy = node.state.lock().unwrap();
        assert!(waits(quickly(|| m.engine.stat(ino))));
        assert!(waits(quickly(|| m.engine.lookup(ROOT, "file".as_ref()))));
        assert!(waits(quickly(|| m.engine.open(ino, false, false))));
        drop(busy);
        assert_eq!(quickly(|| m.engine.stat(ino)).unwrap().size, 3);
        // The lookup that failed must not count
        m.engine.unlink(ROOT, "file".as_ref()).unwrap();
        m.engine.forget(ino, 1);
        assert!(m.engine.node(ino).is_err());
    }

    #[test]
    fn quick_reads_of_plain_files_are_complete() {
        let m = new();
        let content = random(300_000);
        let ino = m.put("file", &content);
        m.engine.open(ino, false, false).unwrap();
        let mut buf = vec![0; 200_000];
        for (at, want) in [(0, 200_000), (200_000, 100_000), (300_000, 0), (400_000, 0)] {
            assert_eq!(quickly(|| m.engine.read(ino, &mut buf, at)).unwrap(), want);
            assert!(buf[..want] == content[(at as usize).min(300_000)..][..want]);
        }
        m.engine.close(ino, false).unwrap();
    }

    /// Opens a file directly, returns whether it is and how often a new handle was made.
    fn open_direct(m: &Mount, ino: u64, write: bool) -> (bool, u32) {
        let made = Cell::new(0);
        let opened = m.engine.open_with(ino, write, false, &|_| {
            made.set(made.get() + 1);
            Some(Arc::new("handle"))
        });
        (opened.unwrap().direct.is_some(), made.get())
    }

    #[test]
    fn all_opens_of_a_file_are_direct_or_none() {
        let m = new();
        let ino = m.put("file", &text(500_000));
        assert_eq!(open_direct(&m, ino, false), (true, 1));
        assert_eq!(open_direct(&m, ino, true), (true, 0), "the same handle");
        m.engine.close(ino, false).unwrap();
        m.engine.close(ino, true).unwrap();
        m.compress(ino);
        assert_eq!(open_direct(&m, ino, false), (false, 0), "not a compressed file");
        assert_eq!(open_direct(&m, ino, true), (false, 0), "unpacked, but the first one still reads through us");
        m.engine.close(ino, false).unwrap();
        m.engine.close(ino, true).unwrap();
        assert_eq!(open_direct(&m, ino, true), (true, 1));
        m.engine.close(ino, true).unwrap();

        let small = m.put("small", &text(50_000));
        assert_eq!(open_direct(&m, small, false), (false, 0), "takes longer than it saves");
        assert_eq!(open_direct(&m, small, true), (false, 0));
        m.engine.close(small, false).unwrap();
        m.engine.close(small, true).unwrap();
        assert_eq!(open_direct(&m, small, true), (true, 1));
    }

    #[test]
    fn direct_file_is_not_swapped() {
        let m = new();
        let content = text(500_000);
        let ino = m.put("file", &content);
        let mut opened = false;
        let outcome = m.engine.compress(ino, &mut || {
            if !opened {
                assert!(open_direct(&m, ino, false).0);
                opened = true;
            }
            true
        });
        assert_eq!(outcome.unwrap(), Outcome::InUse);
        assert!(m.raw("file") == content);
        assert_eq!(m.engine.waiting(), 0);
        m.engine.close(ino, false).unwrap();
        assert_eq!(m.engine.waiting(), 1, "tried again later");
        assert_eq!(m.compress(ino), Outcome::Compressed);
    }

    #[test]
    fn wraps_only_when_nobody_has_the_file_open() {
        let m = new();
        m.put_compressed("original", &text(500_000));
        let ours = m.raw("original");
        let ino = m.put("copy", b"");
        m.engine.open(ino, false, false).unwrap();
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, &ours, 0).unwrap();
        m.engine.close(ino, true).unwrap();
        assert!(m.raw("copy") == ours, "the reader has it open");
        assert_eq!(m.engine.stat(ino).unwrap().size, ours.len() as u64);
        assert!(m.read_open(ino) == ours);
        assert!(waits(quickly(|| m.engine.close(ino, false))));
        m.engine.close(ino, false).unwrap();
        assert!(m.raw("copy") != ours);
        assert!(m.get(ino) == ours);
    }

    #[test]
    fn copies_between_files() {
        let m = new();
        let content = text(700_000);
        for compressed in [false, true] {
            let from = m.put(&format!("from {compressed}"), &content);
            if compressed {
                m.compress(from);
            }
            let to = m.put(&format!("to {compressed}"), b"abcdef");
            m.engine.open(from, false, false).unwrap();
            m.engine.open(to, true, false).unwrap();
            let mut done = 0;
            loop {
                match m.engine.copy(from, 1000 + done, to, 3 + done, 1 << 30).unwrap() {
                    0 => break,
                    n => done += n,
                }
            }
            assert_eq!(done, 699_000);
            m.engine.close(from, false).unwrap();
            m.engine.close(to, true).unwrap();
            let got = m.get(to);
            assert!(got[..3] == *b"abc" && got[3..] == content[1000..]);
            assert_eq!(m.compress(to), Outcome::Compressed, "the copy is a written file");
        }
    }

    #[test]
    fn tells_when_a_file_was_swapped() {
        let m = new();
        let told = Arc::new(Mutex::new(Vec::new()));
        let list = told.clone();
        m.engine.when_swapped(move |ino| list.lock().unwrap().push(ino));
        let ino = m.put_compressed("file", &text(500_000));
        let other = m.put("random", &random(100_000));
        m.compress(other);
        assert_eq!(*told.lock().unwrap(), [ino]);
    }

    #[test]
    fn changed_program_loses_its_rights() {
        let m = new();
        if !m.supports_permissions() {
            return;
        }
        let ino = m.put("file", b"abc");
        for (before, after) in [(0o4755, 0o755), (0o6755, 0o755), (0o2745, 0o2745), (0o644, 0o644)] {
            m.engine.set_mode(ino, before).unwrap();
            m.engine.drop_rights(ino).unwrap();
            assert_eq!(m.engine.stat(ino).unwrap().mode & 0o7777, after);
        }
    }

    #[test]
    fn small_and_incompressible_files_stay() {
        let m = new();
        let small = m.put("small", &text(4096));
        assert_eq!(m.compress(small), Outcome::Skipped);
        let content = random(300_000);
        let ino = m.put("random", &content);
        assert_eq!(m.compress(ino), Outcome::NotWorthIt);
        assert!(m.raw("random") == content);
    }

    #[test]
    fn incompressible_is_remembered_until_changed() {
        let m = new();
        let ino = m.put("random", &random(300_000));
        assert_eq!(m.compress(ino), Outcome::NotWorthIt);
        assert_eq!(m.engine.waiting(), 0);
        m.get(ino);
        assert_eq!(m.engine.waiting(), 0, "reading does not queue it again");
        let m = m.again();
        let ino = m.find("random");
        m.get(ino);
        assert_eq!(m.engine.waiting(), 0, "the list says it was checked");
        m.engine.open(ino, true, true).unwrap();
        m.engine.write(ino, &text(300_000), 0).unwrap();
        m.engine.close(ino, true).unwrap();
        assert_eq!(m.engine.waiting(), 1);
        assert_eq!(m.compress(ino), Outcome::Compressed);
    }

    /// Like `cp -p` and `rsync -t`, and like any change on filesystems that store times in steps of 2 s
    fn change_but_keep_time(m: &Mount, ino: u64, content: &[u8]) {
        let time = m.engine.stat(ino).unwrap().mtime;
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, content, 0).unwrap();
        m.engine.close(ino, true).unwrap();
        m.engine.set_times(ino, &times(None, Some(time))).unwrap();
        assert_eq!(m.engine.stat(ino).unwrap().mtime, time);
    }

    #[test]
    fn change_that_keeps_size_and_time_is_noticed() {
        let m = new();
        let ino = m.put("file", &random(300_000));
        assert_eq!(m.compress(ino), Outcome::NotWorthIt);
        change_but_keep_time(&m, ino, &text(300_000));
        assert_eq!(m.engine.waiting(), 1);
        assert_eq!(m.compress(ino), Outcome::Compressed);
    }

    /// The samples can be compressed, all the rest cannot.
    fn looks_better_than_it_is() -> Vec<u8> {
        let (len, sample) = (5_000_000, 65536);
        let mut content = random(len);
        for i in 0..4 {
            content[i * ((len - sample) / 3)..][..sample].copy_from_slice(&text(sample));
        }
        content
    }

    #[test]
    fn same_content_again_is_not_tried_again() {
        let mut m = new();
        let content = looks_better_than_it_is();
        let mut ino = m.put("file", &content);
        // How many pieces were compressed to find out
        let tried = |m: &Mount, ino| {
            let (outcome, pieces) = m.compress_in_pieces(ino);
            assert_eq!(outcome, Outcome::NotWorthIt);
            pieces
        };
        let rewrite = |m: &Mount, ino, content: &[u8]| {
            m.engine.open(ino, true, true).unwrap();
            m.engine.write(ino, content, 0).unwrap();
            m.engine.close(ino, true).unwrap();
        };
        assert!(tried(&m, ino) > 0);
        rewrite(&m, ino, &content);
        assert_eq!(m.engine.waiting(), 1, "nobody looked yet whether it is the same");
        assert_eq!(tried(&m, ino), 0);
        rewrite(&m, ino, &content);
        m = m.again();
        ino = m.find("file");
        assert_eq!(tried(&m, ino), 0, "the hash is saved, too");
        m.get(ino);
        assert_eq!(m.engine.waiting(), 0);
        rewrite(&m, ino, &text(content.len()));
        assert_eq!(m.compress(ino), Outcome::Compressed);
        assert_eq!(m.list("checked"), Vec::<String>::new());
    }

    #[test]
    fn change_while_it_is_checked_is_noticed() {
        let content = looks_better_than_it_is();
        let len = content.len();
        let dir = test_dir();
        // One thread, so that it is certain which piece comes next
        let engine = Engine::new(Lower::open(dir.path()).unwrap(), Options { threads: 1, ..options() });
        let m = Mount { dir, engine };
        let ino = m.put("unchanged", &content);
        let mut calls = 0;
        let count = &mut || {
            calls += 1;
            true
        };
        assert_eq!(m.engine.compress(ino, count).unwrap(), Outcome::NotWorthIt);
        assert!(calls > 1);

        let ino = m.put("file", &content);
        // The piece that is read next stays the same, so it is still found to be too big
        let next = (calls - 1) * format::CHUNK..calls * format::CHUNK;
        let mut changed = text(len);
        changed[next.clone()].copy_from_slice(&content[next]);
        let change_in_last_call = &mut || {
            calls -= 1;
            if calls == 0 {
                change_but_keep_time(&m, ino, &changed);
            }
            true
        };
        assert_eq!(m.engine.compress(ino, change_in_last_call).unwrap(), Outcome::Changed);
        assert_eq!(m.compress(ino), Outcome::Compressed);
    }

    #[test]
    fn files_that_others_use_are_left_alone() {
        let m = new();
        let mut content = text(500_000);
        let ino = m.put("file", &content);
        let path = m.dir.path().join("file");
        if !crate::lower::can_tell_use(&File::open(&path).unwrap()) {
            skip("no leases here");
            return;
        }
        // Like the kernel does it for mapped files, or a program from before mounting
        for write in [false, true] {
            let other = File::options().read(true).write(write).open(&path).unwrap();
            assert_eq!(m.compress(ino), Outcome::InUse);
            assert_eq!(m.engine.waiting(), 1, "tried again later");
            if write {
                other.write_all_at(b"HELLO", 100).unwrap();
                content[100..105].copy_from_slice(b"HELLO");
            }
        }
        assert_eq!(m.compress(ino), Outcome::Compressed);
        assert!(m.get(ino) == content);

        // Opened while it is being compressed
        let ino = m.put("late", &content);
        let mut other = None;
        let outcome = m.engine.compress(ino, &mut || {
            other.get_or_insert_with(|| File::open(m.dir.path().join("late")).unwrap());
            true
        });
        assert_eq!(outcome.unwrap(), Outcome::InUse);
        assert_eq!(m.engine.waiting(), 1);
        assert!(!m.is_compressed("late"));
        drop(other);
        assert_eq!(m.compress(ino), Outcome::Compressed);
    }

    #[test]
    fn file_being_compressed_still_waits() {
        let m = new();
        let ino = m.put("file", &text(500_000));
        m.engine.queue().push(ino, Instant::now());
        assert_eq!(m.engine.queue().next(Duration::from_secs(20)), Some(ino));
        let mut waiting = Vec::new();
        let outcome = m.engine.work_on(ino, &mut || {
            waiting.push(m.engine.waiting());
            true
        });
        assert_eq!(outcome.unwrap(), Outcome::Compressed);
        assert!(!waiting.is_empty() && waiting.iter().all(|n| *n == 1), "{waiting:?}");
        assert_eq!(m.engine.waiting(), 0);
    }

    #[test]
    fn closed_files_are_queued() {
        let m = new();
        let ino = m.put("file", &text(500_000));
        m.put("small", b"x");
        assert_eq!(m.engine.waiting(), 1);
        m.engine.open(ino, false, false).unwrap();
        assert_eq!(m.engine.waiting(), 0, "not while it is open");
        m.engine.close(ino, false).unwrap();
        assert_eq!(m.engine.waiting(), 1);
        m.compress(ino);
        m.get(ino);
        assert_eq!(m.engine.waiting(), 0);
    }

    #[test]
    fn often_changed_file_waits_longer() {
        let m = new();
        let ino = m.put("log", &text(500_000));
        assert_eq!(m.engine.delay(ino), Duration::from_secs(5));
        for want in [20, 80, 320, 1280, 5120, 5120] {
            m.compress(ino);
            m.engine.open(ino, true, false).unwrap();
            m.engine.close(ino, true).unwrap();
            assert_eq!(m.engine.delay(ino), Duration::from_secs(want));
        }
    }

    #[test]
    fn lists_name_compressed_and_checked_files() {
        let m = new();
        m.put_compressed("a", &text(500_000));
        let b = m.put_compressed("b", &text(500_000));
        let r = m.put("r", &random(300_000));
        m.compress(r);
        m.put("new", &text(500_000));
        assert_eq!(m.list("compressed"), ["a", "b"]);
        assert_eq!(m.list("checked"), ["r"]);
        m.engine.open(b, true, false).unwrap();
        m.engine.close(b, true).unwrap();
        assert_eq!(m.list("compressed"), ["a"]);
    }

    #[test]
    fn lists_follow_rename_and_delete() {
        let m = new();
        m.put_compressed("a", &text(500_000));
        m.put_compressed("b", &text(500_000));
        m.put_compressed("c", &text(500_000));
        let r = m.put("r", &random(300_000));
        m.compress(r);
        let rename = |from: &str, to: &str| {
            m.engine.rename(ROOT, from.as_ref(), ROOT, to.as_ref(), RenameFlags::empty()).unwrap();
        };
        m.engine.unlink(ROOT, "a".as_ref()).unwrap();
        rename("b", "x");
        assert_eq!(m.list("compressed"), ["c", "x"]);
        rename("r", "c");
        assert_eq!(m.list("compressed"), ["x"]);
        assert_eq!(m.list("checked"), ["c"]);
        let (sub, _) = m.engine.make_dir(ROOT, "sub".as_ref(), 0o755, me()).unwrap();
        m.engine.rename(ROOT, "x".as_ref(), sub, "y".as_ref(), RenameFlags::empty()).unwrap();
        assert_eq!(m.list("compressed"), Vec::<String>::new());
        let text = fs::read_to_string(m.dir.path().join("sub/.squzefs/compressed")).unwrap();
        assert!(text.contains("\ty\n"), "{text}");
    }

    #[test]
    fn lost_lists_do_not_matter() {
        let m = new();
        let content = text(500_000);
        m.put_compressed("file", &content);
        let m = m.again();
        fs::remove_dir_all(m.dir.path().join(".squzefs")).unwrap();
        fs::create_dir(m.dir.path().join("sub")).unwrap();
        fs::rename(m.dir.path().join("file"), m.dir.path().join("sub/moved")).unwrap();
        let (sub, _) = m.engine.lookup(ROOT, "sub".as_ref()).unwrap();
        let (ino, meta) = m.engine.lookup(sub, "moved".as_ref()).unwrap();
        assert_eq!(meta.size, 500_000);
        assert!(m.get(ino) == content);
    }

    #[test]
    fn stale_lists_do_not_matter() {
        let m = new();
        m.put_compressed("a", &text(500_000));
        let r = m.put("r", &random(300_000));
        m.compress(r);
        let m = m.again();
        // Someone exchanged the files while nothing was mounted
        let at = |name: &str| m.dir.path().join(name);
        fs::rename(at("a"), at("t")).unwrap();
        fs::rename(at("r"), at("a")).unwrap();
        fs::rename(at("t"), at("r")).unwrap();
        assert_eq!(m.engine.stat(m.find("a")).unwrap().size, 300_000);
        assert!(m.get(m.find("a")) == m.raw("a"));
        assert!(m.get(m.find("r")) == text(500_000));
    }

    #[test]
    fn crash_before_lists_are_saved() {
        let mut m = new();
        let content = text(500_000);
        // Without and with lists from before
        for name in ["file", "second"] {
            m.put_compressed(name, &content);
            m = m.after_crash();
            let ino = m.find(name);
            assert_eq!(m.engine.stat(ino).unwrap().size, 500_000, "{name}");
            assert!(m.get(ino) == content);
            m.settle();
            assert!(m.is_complete("."));
        }
    }

    #[test]
    fn crash_after_renaming_compressed_files() {
        let mut m = new();
        let content = text(500_000);
        m.put_compressed("a", &content);
        let (folder, _) = m.engine.make_dir(ROOT, "folder".as_ref(), 0o755, me()).unwrap();
        m.put("x", b"plain");
        m.engine.rename(ROOT, "x".as_ref(), folder, "x".as_ref(), RenameFlags::empty()).unwrap();
        m.settle();
        assert!(m.is_complete(".") && m.is_complete("folder"));
        let sizes = |m: &Mount, folder, names: &[(&str, u64)]| {
            for (name, size) in names {
                let (_, meta) = m.engine.lookup(folder, name.as_ref()).unwrap();
                assert_eq!(meta.size, *size, "{name}");
            }
        };
        let rename = |m: &Mount, from, name: &str, to, new: &str, flags| {
            m.engine.rename(from, name.as_ref(), to, new.as_ref(), flags).unwrap();
        };

        rename(&m, ROOT, "a", ROOT, "b", RenameFlags::empty());
        assert!(!m.is_complete("."));
        m = m.after_crash();
        sizes(&m, ROOT, &[("b", 500_000)]);
        m.settle();

        let folder = m.find("folder");
        rename(&m, ROOT, "b", folder, "c", RenameFlags::empty());
        assert!(!m.is_complete("folder"));
        m = m.after_crash();
        let folder = m.find("folder");
        sizes(&m, folder, &[("c", 500_000)]);
        m.put("plain", &random(5000));
        m.settle();
        assert!(m.is_complete("folder"));

        match m.engine.rename(ROOT, "plain".as_ref(), folder, "c".as_ref(), RenameFlags::EXCHANGE) {
            Err(error) if is(&error, &[Errno::INVAL]) => {
                skip("cannot exchange files here");
                return;
            }
            result => result.unwrap(),
        }
        assert!(!m.is_complete("."));
        assert!(m.is_complete("folder"), "a plain file changes nothing");
        m = m.after_crash();
        let folder = m.find("folder");
        sizes(&m, ROOT, &[("plain", 500_000)]);
        sizes(&m, folder, &[("c", 5000)]);
    }

    #[test]
    fn folder_that_stays_keeps_its_lists() {
        let m = new();
        for name in ["full", "other"] {
            let (folder, _) = m.engine.make_dir(ROOT, name.as_ref(), 0o755, me()).unwrap();
            m.put("x", b"plain");
            m.engine.rename(ROOT, "x".as_ref(), folder, "x".as_ref(), RenameFlags::empty()).unwrap();
        }
        let full = m.find("full");
        // Not saved yet, so only we know it
        let knows_all = || m.engine.with_lists(&m.engine.tree.read().unwrap(), full, |lists| lists.complete).unwrap();
        assert!(knows_all());
        assert!(m.engine.remove_dir(ROOT, "full".as_ref()).is_err());
        assert!(knows_all(), "after rmdir");
        assert!(m.engine.rename(ROOT, "other".as_ref(), ROOT, "full".as_ref(), RenameFlags::empty()).is_err());
        assert!(knows_all(), "after rename");
        m.engine.unlink(full, "x".as_ref()).unwrap();
        m.engine.remove_dir(ROOT, "full".as_ref()).unwrap();
        assert!(m.engine.lookup(ROOT, "full".as_ref()).is_err());
    }

    #[test]
    fn plain_files_are_not_read_to_list_them() {
        let m = new();
        let content = text(500_000);
        let packed = m.put_compressed("packed", &content);
        m.put("plain", &content);
        let stored = m.engine.stored_size(packed).unwrap().unwrap();
        // Whoever looks into the file would find a compressed one. Only that shows who did.
        let raw = m.raw("packed");
        m.settle();
        let m = m.again();
        fs::write(m.dir.path().join("plain"), &raw).unwrap();
        fs::write(m.dir.path().join("other"), &raw).unwrap();
        let size = |m: &Mount, name: &str| m.engine.lookup(ROOT, name.as_ref()).unwrap().1.size;
        assert_eq!((size(&m, "plain"), size(&m, "packed")), (stored, 500_000));

        // But nobody gets to use it like that
        let told = Arc::new(AtomicU64::new(0));
        let tell = told.clone();
        m.engine.when_swapped(move |ino| tell.store(ino, Ordering::Relaxed));
        let ino = m.find("plain");
        assert!(m.get(ino) == content);
        assert_eq!(told.load(Ordering::Relaxed), ino, "the kernel must ask for the size again");
        assert_eq!(size(&m, "plain"), 500_000);
        let ino = m.find("other");
        assert_eq!(m.compress(ino), Outcome::Skipped, "is compressed already");
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, b"HELLO", 0).unwrap();
        m.engine.close(ino, true).unwrap();
        assert_eq!(size(&m, "other"), 500_000);
        assert_eq!(m.raw("other").len(), 500_000);
    }

    #[test]
    fn recheck_finds_what_was_changed_outside() {
        let m = new();
        let content = text(500_000);
        m.put_compressed("packed", &content);
        let raw = m.raw("packed");
        m.settle();
        let Mount { dir, engine } = m.again();
        drop(engine);
        fs::write(dir.path().join("restored"), &raw).unwrap();
        let engine = Engine::new(open_again(dir.path()), Options { recheck: true, ..options() });
        let m = Mount { dir, engine };
        let size = |m: &Mount| m.engine.lookup(ROOT, "restored".as_ref()).unwrap().1.size;
        assert_eq!(size(&m), 500_000);
        m.settle();
        assert_eq!(size(&m.again()), 500_000, "listed now");
    }

    #[test]
    fn lists_are_not_complete_while_a_file_arrives() {
        let m = new();
        let ino = m.put("file", &text(500_000));
        m.settle();
        assert!(m.is_complete("."));
        let arrival = m.engine.announce_here(ino).unwrap();
        assert!(!m.is_complete("."));
        m.engine.save_lists();
        assert!(!m.is_complete("."), "saved in the middle of it");
        drop(arrival);
        m.compress(ino);
        m.engine.save_lists();
        assert!(m.is_complete("."));
        assert!(waits(quickly(|| m.engine.rename(ROOT, "file".as_ref(), ROOT, "new".as_ref(), RenameFlags::empty()))));
        assert!(m.dir.path().join("file").exists());
    }

    #[test]
    fn unlinked_open_file_can_be_written() {
        let m = new();
        let mut content = text(500_000);
        let ino = m.put_compressed("file", &content);
        m.engine.open(ino, false, false).unwrap();
        m.engine.unlink(ROOT, "file".as_ref()).unwrap();
        assert!(m.read_open(ino) == content);
        m.engine.open(ino, true, false).unwrap();
        m.engine.write(ino, b"HELLO", 0).unwrap();
        content[..5].copy_from_slice(b"HELLO");
        assert!(m.read_open(ino) == content);
        m.engine.close(ino, true).unwrap();
        m.engine.close(ino, false).unwrap();
        assert_eq!(m.engine.waiting(), 0);
        assert_eq!(m.list("compressed"), Vec::<String>::new());
        let left: Vec<_> = fs::read_dir(m.dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(left.is_empty() || left == [".squzefs"], "{left:?}");
    }

    #[test]
    fn damaged_file_is_an_error_not_wrong_data() {
        let m = new();
        let ino = m.put_compressed("file", &text(500_000));
        let path = m.dir.path().join("file");
        let mut raw = fs::read(&path).unwrap();
        raw[5000] ^= 0xff;
        fs::write(&path, raw).unwrap();
        m.engine.open(ino, false, false).unwrap();
        let error = m.engine.read(ino, &mut [0; 100], 0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        m.engine.close(ino, false).unwrap();
        // It must not be replaced by half of its content
        assert!(m.engine.open(ino, true, false).is_err());
        assert!(m.is_compressed("file"));
    }

    #[test]
    fn no_temporary_files_are_left() {
        let m = new();
        let ino = m.put_compressed("file", &text(500_000));
        m.compress(m.put("random", &random(300_000)));
        m.engine.open(ino, true, false).unwrap();
        m.engine.close(ino, true).unwrap();
        m.engine.save_lists();
        let mut names: Vec<_> = fs::read_dir(m.dir.path().join(".squzefs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["checked", "compressed"]);
    }
}
