//! Random operations, compared with what plain memory would do, while files are being
//! compressed all the time.

mod common;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use squeezefs::worker::Worker;

const PROGRAM: &str = env!("CARGO_BIN_EXE_squeezefs");

fn seconds() -> u64 {
    std::env::var("SQUEEZEFS_STRESS_SECONDS").map_or(5, |text| text.parse().unwrap())
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % limit.max(1)
    }

    /// Sometimes text, sometimes noise, sometimes zeros
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = 1 + self.below(max);
        match self.below(4) {
            0 => (0..len).map(|_| self.below(256) as u8).collect(),
            1 => vec![0; len],
            _ => {
                let start = self.below(1000);
                text(len + start)[start..].to_vec()
            }
        }
    }
}

struct Open {
    name: String,
    file: File,
    write: bool,
}

fn check(got: &[u8], want: &[u8], what: &str) {
    if got != want {
        let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
        panic!("{what}: different at {at}, length {} instead of {}", got.len(), want.len());
    }
}

/// One thread works in one folder. Returns what the files must contain.
fn work(m: &Mount, folder: &str, seed: u64, end: Instant) -> BTreeMap<String, Vec<u8>> {
    let mut random = Random(seed);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut open: Vec<Open> = Vec::new();
    let at = |name: &str| m.at(folder).join(name);
    let mut log = Vec::new();
    while Instant::now() < end {
        let name = format!("file{}", random.below(6));
        let action = random.below(100);
        log.push((action, name.clone()));
        let context = || format!("{folder}/{name}, seed {seed}, last {:?}", &log[log.len().saturating_sub(12)..]);
        let known = files.contains_key(&name);
        match action {
            0..15 => {
                let content = random.bytes(600_000);
                fs::write(at(&name), &content).unwrap();
                files.insert(name, content);
            }
            15..35 if known => {
                let content = files.get_mut(&name).unwrap();
                let file = OpenOptions::new().write(true).open(at(&name)).unwrap();
                for _ in 0..=random.below(3) {
                    let data = random.bytes(70_000);
                    let offset = random.below(content.len() + 50_000);
                    file.write_all_at(&data, offset as u64).unwrap();
                    content.resize(content.len().max(offset + data.len()), 0);
                    content[offset..offset + data.len()].copy_from_slice(&data);
                }
            }
            35..40 if known => {
                let content = files.get_mut(&name).unwrap();
                let len = random.below(content.len() * 2);
                let file = OpenOptions::new().write(true).open(at(&name)).unwrap();
                file.set_len(len as u64).unwrap();
                content.resize(len, 0);
            }
            40..60 if known => {
                let got = fs::read(at(&name)).unwrap();
                check(&got, &files[&name], &context());
                assert_eq!(fs::metadata(at(&name)).unwrap().len(), got.len() as u64);
            }
            60..65 if known => {
                fs::remove_file(at(&name)).unwrap();
                files.remove(&name);
                open.retain(|open| open.name != name);
            }
            65..72 if known => {
                let to = format!("file{}", random.below(6));
                if to != name {
                    fs::rename(at(&name), at(&to)).unwrap();
                    let content = files.remove(&name).unwrap();
                    files.insert(to.clone(), content);
                    open.retain(|open| open.name != to);
                    open.iter_mut().filter(|open| open.name == name).for_each(|open| open.name = to.clone());
                }
            }
            72..80 if known && open.len() < 4 => {
                let write = random.below(2) == 0;
                let file = OpenOptions::new().read(true).write(write).open(at(&name)).unwrap();
                open.push(Open { name, file, write });
            }
            80..90 if !open.is_empty() => {
                let open = &open[random.below(open.len())];
                let content = files.get_mut(&open.name).unwrap();
                if open.write {
                    let data = random.bytes(9000);
                    let offset = random.below(content.len() + 1);
                    open.file.write_all_at(&data, offset as u64).unwrap();
                    content.resize(content.len().max(offset + data.len()), 0);
                    content[offset..offset + data.len()].copy_from_slice(&data);
                }
                let offset = random.below(content.len());
                let mut buf = vec![0; random.below(200_000)];
                let n = open.file.read_at(&mut buf, offset as u64).unwrap();
                let want = &content[offset..(offset + buf.len()).min(content.len())];
                check(&buf[..n], want, &context());
            }
            90..95 if !open.is_empty() => drop(open.swap_remove(random.below(open.len()))),
            95..98 if known => {
                let ino = fs::metadata(at(&name)).unwrap().ino();
                let _ = m.engine.compress(ino, &mut || true);
            }
            98.. => std::thread::sleep(Duration::from_millis(random.below(30) as u64)),
            _ => {}
        }
    }
    files
}

fn verify(folder: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let found: Vec<_> = names(folder).into_iter().filter(|name| name != ".squzefs").collect();
    assert_eq!(found, files.keys().cloned().collect::<Vec<_>>());
    for (name, content) in files {
        check(&fs::read(folder.join(name)).unwrap(), content, &format!("{} at the end", folder.join(name).display()));
    }
}

#[test]
fn random_operations() {
    let m = Mount::with_delay(Duration::ZERO);
    let worker = Worker::start(m.engine.clone(), 1.0).unwrap();
    let seed = std::process::id() as u64 * 1000 + 1;
    let end = Instant::now() + Duration::from_secs(seconds());
    let folders: Vec<_> = (0..6).map(|i| format!("folder{i}")).collect();
    folders.iter().for_each(|folder| fs::create_dir(m.at(folder)).unwrap());
    let results: Vec<_> = std::thread::scope(|scope| {
        let m = &m;
        let threads: Vec<_> = (0..)
            .zip(&folders)
            .map(|(i, folder)| scope.spawn(move || work(m, folder, seed + i, end)))
            .collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    for (folder, files) in folders.iter().zip(&results) {
        verify(&m.at(folder), files);
    }
    drop(worker);
    let dirs = m.unmount();
    let source = dirs[0].path();

    // A new start finds the same, and so does everybody after unpacking
    let output = Command::new(PROGRAM).arg("decompress").arg(source).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    for (folder, files) in folders.iter().zip(&results) {
        assert!(!source.join(folder).join(".squzefs").exists());
        verify(&source.join(folder), files);
    }
}

/// The process is killed at any moment. What was written before must be there.
#[test]
fn killed_at_any_moment() {
    let dir = test_dir();
    let dir = dir.path();
    let mut random = Random(std::process::id() as u64 * 1000 + 7);
    let mut files = BTreeMap::new();
    let end = Instant::now() + Duration::from_secs(seconds());
    let mut rounds = 0;
    while Instant::now() < end {
        rounds += 1;
        let mut daemon = Command::new(PROGRAM)
            .args(["--foreground", "--delay", "0", "--idle-threshold", "100"])
            .arg(dir)
            .spawn()
            .unwrap();
        let mounts = || fs::read_to_string("/proc/self/mounts").unwrap();
        let line = format!(" {} fuse.squeezefs", dir.canonicalize().unwrap().display());
        wait_until("mounted", || mounts().contains(&line));
        for _ in 0..1 + random.below(30) {
            let name = format!("file{}", random.below(12));
            let content: &mut Vec<u8> = files.entry(name.clone()).or_default();
            let path = dir.join(name);
            match random.below(3) {
                0 => {
                    *content = random.bytes(400_000);
                    fs::write(path, content).unwrap();
                }
                1 => {
                    let data = random.bytes(5000);
                    let file = OpenOptions::new().write(true).create(true).truncate(false).open(path).unwrap();
                    file.write_all_at(&data, content.len() as u64).unwrap();
                    content.extend(data);
                }
                _ => {
                    OpenOptions::new().append(true).create(true).open(&path).unwrap();
                    check(&fs::read(&path).unwrap(), content, &path.display().to_string());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(random.below(60) as u64));
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        wait_until("unmounted", || {
            let quiet = |program: &str| Command::new(program).arg("-u").arg(dir).stderr(Stdio::null()).status();
            let _ = quiet("fusermount3").or_else(|_| quiet("umount"));
            !mounts().contains(&line)
        });
    }
    eprintln!("killed {rounds} times");
    let output = Command::new(PROGRAM).arg("decompress").arg(dir).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!dir.join(".squzefs").exists());
    verify(dir, &files);
}
