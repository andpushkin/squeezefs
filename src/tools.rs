//! The commands besides mounting.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use rustix::fs::{FileType, XattrFlags, getxattr, setxattr};
use rustix::io::Errno;

use crate::crew;
use crate::engine::{Engine, Options};
use crate::fs::{COMPRESS, QUEUE, STORED};
use crate::lower::Lower;
use crate::tree::ROOT;

fn number(path: &Path, name: &str) -> Option<u64> {
    let mut buf = [0; 32];
    let len = getxattr(path, name, &mut buf).ok()?;
    std::str::from_utf8(&buf[..len]).ok()?.parse().ok()
}

pub fn is_mounted(path: &Path) -> bool {
    number(path, QUEUE).is_some()
}

/// Whether a mounted squeezefs shows the files of this directory, here or somewhere else
fn is_source(path: &Path) -> bool {
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    // Written like that by the kernel
    let written = path.display().to_string().replace('\\', "\\134").replace(' ', "\\040");
    mounts.lines().any(|line| {
        let mut fields = line.split(' ');
        fields.next() == Some(&written) && fields.nth(1) == Some("fuse.squeezefs")
    })
}

/// Opens a source directory. One that was just unmounted is still in use until its squeezefs has
/// saved the lists, so this waits for it.
pub fn open_source(source: &Path) -> io::Result<Lower> {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        match Lower::open(source) {
            Err(error)
                if error.kind() == io::ErrorKind::ResourceBusy && !is_source(source) && Instant::now() < end =>
            {
                sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

fn need_mount(path: &Path) -> io::Result<()> {
    fs::symlink_metadata(path)?;
    match is_mounted(path) {
        true => Ok(()),
        false => Err(io::Error::other("is not in a mounted squeezefs")),
    }
}

/// Calls `visit` for each regular file, once for files with several names.
fn each_file(path: &Path, visit: &mut dyn FnMut(&Path, &Metadata)) -> io::Result<()> {
    let device = fs::symlink_metadata(path)?.dev();
    let mut seen = HashSet::new();
    let mut left = vec![path.to_owned()];
    while let Some(path) = left.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            // Deleted meanwhile
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.dev() != device {
            continue;
        }
        if meta.is_dir() {
            match fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        left.push(entry?.path());
                    }
                }
                Err(error) => eprintln!("squeezefs: {}: {error}", path.display()),
            }
        } else if meta.is_file() && (meta.nlink() == 1 || seen.insert(meta.ino())) {
            visit(&path, &meta);
        }
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "kB", "MB", "GB"] {
        if value < 999.95 {
            return if unit == "B" { format!("{bytes} B") } else { format!("{value:.1} {unit}") };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

fn files(count: u64) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

pub fn status(path: &Path) -> io::Result<()> {
    need_mount(path)?;
    let (mut count, mut total, mut packed, mut packed_total, mut packed_stored) = (0, 0, 0, 0, 0);
    each_file(path, &mut |path, meta| {
        count += 1;
        total += meta.len();
        if let Some(stored) = number(path, STORED) {
            packed += 1;
            packed_total += meta.len();
            packed_stored += stored;
        }
    })?;
    let stored = total - packed_total + packed_stored;
    let saved = if total == 0 { 0.0 } else { 100.0 * (1.0 - stored as f64 / total as f64) };
    println!(
        "{}: {}, {}, stored in {} ({saved:.0}% saved)",
        path.display(),
        files(count),
        size(total),
        size(stored)
    );
    println!("Compressed: {}, {} in {}", files(packed), size(packed_total), size(packed_stored));
    println!("Waiting: {}", files(number(path, QUEUE).unwrap_or(0)));
    Ok(())
}

/// Compresses all files that are worth it, now and with all processors. Returns false if one
/// could not be done.
pub fn compress(path: &Path) -> io::Result<bool> {
    need_mount(path)?;
    let mut files_left = Vec::new();
    each_file(path, &mut |path, _| files_left.push(path.to_owned()))?;
    let count = files_left.len() as u64;
    let files_left = Mutex::new(files_left.into_iter());
    let [packed, in_use, failed] = [const { AtomicU64::new(0) }; 3];
    let work = || {
        while let Some(path) = { files_left.lock().unwrap().next() } {
            if number(&path, STORED).is_some() {
                continue;
            }
            let counter = match setxattr(&path, COMPRESS, b"", XattrFlags::empty()) {
                Ok(()) if number(&path, STORED).is_some() => &packed,
                // Deleted meanwhile
                Ok(()) | Err(Errno::NOENT) => continue,
                Err(Errno::BUSY) => &in_use,
                Err(error) => {
                    eprintln!("squeezefs: {}: {error}", path.display());
                    &failed
                }
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..std::thread::available_parallelism().map_or(1, |n| n.get()) {
            scope.spawn(work);
        }
        work();
    });
    let mut line = format!("Compressed {} of {}", packed.into_inner(), files(count));
    if let in_use @ 1.. = in_use.into_inner() {
        line += &format!(", {in_use} in use");
    }
    println!("{line}");
    Ok(failed.into_inner() == 0)
}

/// Turns a source directory back into plain files. Returns false if one could not be done.
pub fn decompress(path: &Path) -> io::Result<bool> {
    if is_mounted(path) {
        return Err(io::Error::other("is mounted, unmount it first"));
    }
    let threads = crew::processors();
    let options = Options { level: 1, min_saving: 0.0, delay: Duration::ZERO, recheck: true, threads };
    let engine = Engine::new(open_source(path)?, options);
    let [done, failed] = [const { AtomicU64::new(0) }; 2];
    decompress_folder(&engine, ROOT, path, &done, &failed)?;
    println!("Decompressed {}", files(done.into_inner()));
    Ok(failed.into_inner() == 0)
}

/// Returns whether nothing is left that needs squeezefs.
fn decompress_folder(
    engine: &Engine,
    folder: u64,
    path: &Path,
    done: &AtomicU64,
    failed: &AtomicU64,
) -> io::Result<bool> {
    let entries = engine.entries(folder)?;
    let all_plain = AtomicBool::new(true);
    engine.urgent_crew().each(entries.len(), 1, &mut || true, &|index| {
        let (_, kind, name) = &entries[index];
        let path = path.join(name);
        let decompress = || {
            let (ino, _) = engine.lookup(folder, name)?;
            let result = match kind {
                FileType::Directory => decompress_folder(engine, ino, &path, done, failed),
                FileType::RegularFile => engine.unpack(ino).map(|unpacked| {
                    done.fetch_add(u64::from(unpacked), Ordering::Relaxed);
                    true
                }),
                _ => Ok(true),
            };
            engine.forget(ino, 1);
            result
        };
        let plain = decompress().unwrap_or_else(|error| {
            eprintln!("squeezefs: {}: {error}", path.display());
            failed.fetch_add(1, Ordering::Relaxed);
            false
        });
        all_plain.fetch_and(plain, Ordering::Relaxed);
        Ok(true)
    })?;
    let all_plain = all_plain.into_inner();
    if all_plain {
        engine.remove_lists(folder);
    }
    Ok(all_plain)
}
