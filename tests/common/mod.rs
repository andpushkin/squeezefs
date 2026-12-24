#![allow(dead_code)]

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use squeezefs::engine::{Engine, Options, Outcome};
use squeezefs::format;
use squeezefs::fs::{Wishes, mount};
use squeezefs::lower::Lower;
use tempfile::TempDir;

pub fn test_dir() -> TempDir {
    match std::env::var_os("SQUEEZEFS_TEST_DIR") {
        Some(base) => tempfile::tempdir_in(base).unwrap(),
        None => tempfile::tempdir().unwrap(),
    }
}

/// Whether to run the tests with `--write-cache`
pub fn write_cache() -> bool {
    std::env::var_os("SQUEEZEFS_TEST_WRITE_CACHE").is_some()
}

/// A mounted squeezefs
pub struct Mount {
    pub engine: Arc<Engine>,
    session: Option<fuser::BackgroundSession>,
    source: PathBuf,
    mountpoint: PathBuf,
    // Removed last
    dirs: Vec<TempDir>,
}

impl Mount {
    pub fn new() -> Mount {
        Mount::with_delay(Duration::from_secs(3600))
    }

    pub fn with_delay(delay: Duration) -> Mount {
        let (source, mountpoint) = (test_dir(), tempfile::tempdir().unwrap());
        let (s, m) = (source.path().to_owned(), mountpoint.path().to_owned());
        Mount::on(&s, &m, delay, vec![source, mountpoint])
    }

    pub fn in_place(source: TempDir) -> Mount {
        let path = source.path().to_owned();
        Mount::on(&path, &path, Duration::from_secs(3600), vec![source])
    }

    fn on(source: &Path, mountpoint: &Path, delay: Duration, dirs: Vec<TempDir>) -> Mount {
        requests_get_their_own_pages();
        let options = Options { level: 3, min_saving: 0.3, delay, recheck: false, threads: 3 };
        let mut lower = Lower::open(source);
        // Another test that starts fusermount3 right now holds a copy of the lock until exec
        wait_until("source is free", || {
            if lower.as_ref().is_err_and(|error| error.kind() == ErrorKind::ResourceBusy) {
                lower = Lower::open(source);
            }
            lower.is_ok()
        });
        let engine = Arc::new(Engine::new(lower.unwrap(), options));
        let wishes = Wishes { write_cache: write_cache(), ..Wishes::default() };
        let session = mount(engine.clone(), source, mountpoint, &wishes).unwrap().spawn().unwrap();
        Mount {
            engine,
            session: Some(session),
            source: source.to_owned(),
            mountpoint: mountpoint.to_owned(),
            dirs,
        }
    }

    /// A path in the mount
    pub fn at(&self, name: &str) -> PathBuf {
        self.mountpoint.join(name)
    }

    /// The same path in the source directory. Not for mounts in place.
    pub fn below(&self, name: &str) -> PathBuf {
        self.source.join(name)
    }

    pub fn is_compressed(&self, name: &str) -> bool {
        format::logical_size(&File::open(self.below(name)).unwrap()).unwrap().is_some()
    }

    pub fn compress(&self, name: &str) -> Outcome {
        let ino = fs::symlink_metadata(self.at(name)).unwrap().ino();
        // The kernel may tell us about a close a little later
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            match self.engine.compress(ino, &mut || true).unwrap() {
                Outcome::InUse if Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
                outcome => return outcome,
            }
        }
    }

    pub fn put_compressed(&self, name: &str, content: &[u8]) {
        fs::write(self.at(name), content).unwrap();
        assert_eq!(self.compress(name), Outcome::Compressed);
    }

    pub fn unmount(mut self) -> Vec<TempDir> {
        self.session.take().unwrap().umount_and_join().unwrap();
        std::mem::take(&mut self.dirs)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        drop(self.session.take());
    }
}

/// Must be called before mounting in a process that has other mounts, like that of the tests.
///
/// fuser forks to start fusermount3. The kernel may be writing a request for another mount into
/// its buffer at that moment. If the first page of the buffer also holds data of the allocator,
/// a write to that data gives us a copy of the page, and the request ends up in the old one,
/// which only the child has then. The request is never answered. Large blocks that are mapped
/// have pages of their own, but by default the allocator stops mapping them after the first
/// was freed. The program itself has one mount and does not fork while it answers.
fn requests_get_their_own_pages() {
    #[cfg(target_env = "gnu")]
    // SAFETY: only changes a setting of the allocator, which locks it itself
    assert_eq!(unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20) }, 1);
}

pub fn text(len: usize) -> Vec<u8> {
    let mut out: Vec<u8> =
        (0..).map(|i: u32| format!("line {i}\n")).take(len / 7 + 1).collect::<String>().into();
    out.truncate(len);
    out
}

pub fn random(len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    File::open("/dev/urandom").unwrap().read_exact(&mut out).unwrap();
    out
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "waited too long: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// For tests that need something that not every filesystem has
pub fn skip(why: &str) {
    eprintln!("skipped: {why}");
}
