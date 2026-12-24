//! The program as it is used, in a process of its own.

mod common;

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, SystemTime};

use common::*;
use rustix::fs::{XattrFlags, getxattr, setxattr};

/// Can be a copy of the program that has a capability.
fn program() -> Command {
    Command::new(std::env::var_os("SQUEEZEFS_TEST_PROGRAM").unwrap_or(env!("CARGO_BIN_EXE_squeezefs").into()))
}

fn run(args: &[&str], paths: &[&Path]) -> Output {
    program().args(args).args(paths).output().unwrap()
}

fn ok(output: Output) -> String {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    String::from_utf8(output.stdout).unwrap()
}

fn error(output: Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

fn is_mounted(path: &Path) -> bool {
    let path = path.canonicalize().unwrap();
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
    mounts.lines().any(|line| {
        let fields: Vec<_> = line.split(' ').collect();
        Path::new(fields[1]) == path && fields[2] == "fuse.squeezefs"
    })
}

fn unmount(path: &Path) {
    // Root does not need the helper, and may not have it
    let done = |program: &str, args: &[&str]| {
        Command::new(program).args(args).arg(path).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    };
    wait_until("unmounted", || done("fusermount3", &["-u"]) || done("umount", &[]) || !is_mounted(path));
}

/// Unmounts at the end of a test, also if it fails
struct Mounted(PathBuf);

impl Drop for Mounted {
    fn drop(&mut self) {
        if is_mounted(&self.0) {
            unmount(&self.0);
        }
    }
}

/// In the foreground, so that we know the process
struct Daemon {
    child: Child,
    _mounted: Mounted,
}

impl Daemon {
    fn start(args: &[&str], dir: &Path) -> Daemon {
        let child = program()
            .arg("--foreground")
            .args(write_cache().then_some("--write-cache"))
            .args(args).arg(dir).spawn().unwrap();
        let daemon = Daemon { child, _mounted: Mounted(dir.to_owned()) };
        wait_until("mounted", || is_mounted(dir));
        daemon
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn is_compressed(path: &Path) -> bool {
    getxattr(path, "user.squeezefs.stored", &mut [0; 20]).is_ok()
}

#[test]
fn mounts_in_place_in_the_background() {
    let dir = test_dir();
    let dir = dir.path();
    fs::write(dir.join("old"), "old").unwrap();
    assert_eq!(ok(run(&[], &[dir])), "");
    let _mounted = Mounted(dir.to_owned());
    assert!(is_mounted(dir));
    assert_eq!(fs::read(dir.join("old")).unwrap(), b"old");
    fs::write(dir.join("new"), text(500_000)).unwrap();
    wait_until("closed", || setxattr(dir.join("new"), "user.squeezefs.compress", b"", XattrFlags::empty()).is_ok());
    unmount(dir);
    assert!(!is_mounted(dir));
    assert!(fs::metadata(dir.join("new")).unwrap().len() < 300_000);
    wait_until("the lists are saved", || dir.join(".squzefs/compressed").exists());
}

#[test]
fn separate_mountpoint() {
    let (dir, mountpoint) = (test_dir(), tempfile::tempdir().unwrap());
    ok(run(&[], &[dir.path(), mountpoint.path()]));
    let _mounted = Mounted(mountpoint.path().to_owned());
    fs::write(mountpoint.path().join("file"), "x").unwrap();
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"x");
}

#[test]
fn sigterm_unmounts() {
    let dir = test_dir();
    let mut daemon = Daemon::start(&[], dir.path());
    let pid = rustix::process::Pid::from_child(&daemon.child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    wait_until("stopped", || daemon.child.try_wait().unwrap().is_some());
    assert!(daemon.child.wait().unwrap().success());
    assert!(!is_mounted(dir.path()));
}

#[test]
fn sigterm_right_after_mounting() {
    for _ in 0..30 {
        let dir = test_dir();
        let mut child = program().arg("--foreground").arg(dir.path()).spawn().unwrap();
        while !is_mounted(dir.path()) {}
        let _mounted = Mounted(dir.path().to_owned());
        rustix::process::kill_process(rustix::process::Pid::from_child(&child), rustix::process::Signal::TERM).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!is_mounted(dir.path()));
    }
}

#[test]
fn compresses_by_itself() {
    let dir = test_dir();
    let daemon = Daemon::start(&["--delay", "0", "--idle-threshold", "100", "--level", "1"], dir.path());
    let file = dir.path().join("file");
    fs::write(&file, text(500_000)).unwrap();
    wait_until("compressed", || is_compressed(&file));
    assert!(fs::read(&file).unwrap() == text(500_000));
    // Only the thread that compresses gives way to other programs
    let mut nice = Vec::new();
    for task in fs::read_dir(format!("/proc/{}/task", daemon.child.id())).unwrap() {
        let stat = fs::read_to_string(task.unwrap().path().join("stat")).unwrap();
        let (name, rest) = stat.split_once('(').unwrap().1.split_once(") ").unwrap();
        nice.push((name.to_string(), rest.split(' ').nth(16).unwrap().to_string()));
    }
    let own = fs::read_to_string("/proc/self/stat").unwrap();
    let own = own.rsplit_once(") ").unwrap().1.split(' ').nth(16).unwrap().to_string();
    assert!(nice.contains(&("compress".to_string(), "19".to_string())), "{nice:?}");
    assert!(nice.iter().all(|(name, nice)| name == "compress" || *nice == own), "{nice:?}");
}

#[test]
fn status_and_compress() {
    let dir = test_dir();
    let dir = dir.path();
    let _daemon = Daemon::start(&[], dir);
    fs::create_dir(dir.join("sub")).unwrap();
    fs::write(dir.join("a"), text(1_000_000)).unwrap();
    fs::write(dir.join("sub/b"), text(1_000_000)).unwrap();
    fs::write(dir.join("noise"), random(1_000_000)).unwrap();
    wait_until("all closed", || ok(run(&["status"], &[dir])).contains("Waiting: 3 files\n"));
    let before = ok(run(&["status"], &[dir]));
    assert!(before.contains("3 files, 3.0 MB, stored in 3.0 MB (0% saved)\n"), "{before}");
    let open = File::open(dir.join("a")).unwrap();
    assert_eq!(ok(run(&["compress"], &[dir])), "Compressed 1 of 3 files, 1 in use\n");
    drop(open);
    wait_until("closed", || ok(run(&["compress"], &[&dir.join("a")])) == "Compressed 1 of 1 file\n");
    assert!(is_compressed(&dir.join("a")) && is_compressed(&dir.join("sub/b")));
    let after = ok(run(&["status"], &[dir]));
    assert!(after.contains("Compressed: 2 files, 2.0 MB in "), "{after}");
    assert!(after.contains("Waiting: 0 files\n"), "{after}");
    assert!(!after.contains("(0% saved)"), "{after}");
}

#[test]
fn compressed_by_hand_while_waiting_for_an_idle_processor() {
    let dir = test_dir();
    let dir = dir.path();
    // Never idle enough
    let _daemon = Daemon::start(&["--delay=0", "--idle-threshold=0"], dir);
    fs::write(dir.join("a"), text(1_000_000)).unwrap();
    let status = || ok(run(&["status"], &[dir]));
    wait_until("closed", || status().contains("Waiting: 1 file\n"));
    std::thread::sleep(Duration::from_millis(300)); // Now it is due
    assert!(status().contains("Waiting: 1 file\n"), "{}", status());
    assert_eq!(ok(run(&["compress"], &[dir])), "Compressed 1 of 1 file\n");
    assert!(status().contains("Waiting: 0 files\n"), "{}", status());
}

#[test]
fn waits_for_one_that_was_just_unmounted() {
    let dir = test_dir();
    let for_a_while = || {
        let held = File::open(dir.path()).unwrap();
        rustix::fs::flock(&held, rustix::fs::FlockOperation::LockExclusive).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(held);
        })
    };
    fs::write(dir.path().join("file"), "content").unwrap();
    let held = for_a_while();
    ok(run(&[], &[dir.path()]));
    held.join().unwrap();
    let mounted = Mounted(dir.path().to_owned());
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"content");
    drop(mounted);
    ok(run(&["decompress"], &[dir.path()]));
    let held = for_a_while();
    ok(run(&["decompress"], &[dir.path()]));
    held.join().unwrap();
}

#[test]
fn commands_need_a_mount() {
    let dir = test_dir();
    fs::write(dir.path().join("file"), "x").unwrap();
    for command in ["status", "compress"] {
        assert!(error(run(&[command], &[dir.path()])).contains("is not in a mounted squeezefs"));
    }
}

#[test]
fn decompress_restores_plain_files() {
    let dir = test_dir();
    let dir = dir.path();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let daemon = Daemon::start(&[], dir);
    fs::create_dir(dir.join("sub")).unwrap();
    for name in ["a", "sub/b"] {
        fs::write(dir.join(name), text(500_000)).unwrap();
        File::options().write(true).open(dir.join(name)).unwrap().set_modified(time).unwrap();
    }
    wait_until("compressed", || {
        run(&["compress"], &[dir]);
        is_compressed(&dir.join("a")) && is_compressed(&dir.join("sub/b"))
    });
    assert!(error(run(&["decompress"], &[dir])).contains("unmount it first"));
    unmount(dir);
    drop(daemon);
    let packed = fs::read(dir.join("a")).unwrap();
    assert!(packed.len() < 300_000);
    // A program saved a compressed file as it is: this one must stay compressed once
    let daemon = Daemon::start(&[], dir);
    fs::write(dir.join("copy"), &packed).unwrap();
    wait_until("closed", || is_compressed(&dir.join("copy")));
    unmount(dir);
    drop(daemon);

    assert_eq!(ok(run(&["decompress"], &[dir])), "Decompressed 3 files\n");
    for name in ["a", "sub/b"] {
        assert!(fs::read(dir.join(name)).unwrap() == text(500_000));
        assert_eq!(fs::metadata(dir.join(name)).unwrap().modified().unwrap(), time);
    }
    assert!(fs::read(dir.join("copy")).unwrap() == packed);
    assert_eq!(names(dir), ["a", "copy", "sub"]);
    assert_eq!(names(&dir.join("sub")), ["b"]);
}

#[test]
fn refuses_second_mount() {
    let (dir, other) = (test_dir(), tempfile::tempdir().unwrap());
    let _daemon = Daemon::start(&[], dir.path());
    assert!(error(run(&[], &[dir.path()])).contains("already mounted"));
    let (dir, mountpoint) = (test_dir(), tempfile::tempdir().unwrap());
    ok(run(&[], &[dir.path(), mountpoint.path()]));
    let _mounted = Mounted(mountpoint.path().to_owned());
    let message = error(run(&[], &[dir.path(), other.path()]));
    assert!(message.contains("already in use by another squeezefs"), "{message}");
}

#[test]
fn wrong_use_is_explained() {
    let message = error(run(&[], &[Path::new("/does/not/exist")]));
    assert!(message.contains("/does/not/exist: No such file"), "{message}");
    for args in [["--level", "99"], ["--idle-threshold", "101"], ["--min-saving", "100"], ["--delay", "-1"]] {
        assert_eq!(run(&args, &[Path::new("/tmp")]).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn options_as_in_fstab() {
    let dir = test_dir();
    fs::write(dir.path().join("file"), "content").unwrap();
    let options = |path: &Path| {
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
        let line = mounts.lines().rev().find(|line| line.split(' ').nth(1) == path.to_str()).unwrap();
        line.split(' ').nth(3).unwrap().split(',').map(str::to_owned).collect::<Vec<_>>()
    };
    ok(run(&["-o", "rw,noexec,nofail,x-systemd.automount,level=3,min_saving=20,no_busy_wait"], &[dir.path()]));
    let mounted = Mounted(dir.path().to_owned());
    assert!(options(dir.path()).contains(&"noexec".to_owned()));
    fs::write(dir.path().join("file"), "changed").unwrap();
    drop(mounted);
    ok(run(&["-o", "ro", "-o", "noatime"], &[dir.path()]));
    let _mounted = Mounted(dir.path().to_owned());
    assert_eq!(fs::read_to_string(dir.path().join("file")).unwrap(), "changed");
    assert_eq!(fs::write(dir.path().join("file"), "").unwrap_err().kind(), ErrorKind::ReadOnlyFilesystem);
    for wrong in ["unknown", "level=99", "min_saving", "ro=1"] {
        assert_eq!(run(&["-o", wrong], &[Path::new("/tmp")]).status.code(), Some(2), "{wrong}");
    }
}

#[test]
fn called_by_mount() {
    let (dir, bin) = (test_dir(), tempfile::tempdir().unwrap());
    let helper = bin.path().join("mount.squeezefs");
    std::os::unix::fs::symlink(program().get_program(), &helper).unwrap();
    let mount = |args: &[&str]| Command::new(&helper).args([dir.path(), dir.path()]).args(args).output().unwrap();
    ok(mount(&["-f", "-o", "rw"]));
    assert!(!is_mounted(dir.path()), "-f only tries");
    ok(mount(&["-n", "-s", "-o", "rw,nosuid,nodev,level=3", "-t", "squeezefs"]));
    let _mounted = Mounted(dir.path().to_owned());
    assert!(is_mounted(dir.path()));
}

#[test]
fn many_open_files() {
    let dir = test_dir();
    let _daemon = Daemon::start(&[], dir.path());
    let limits = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    let _ = rustix::process::setrlimit(
        rustix::process::Resource::Nofile,
        rustix::process::Rlimit { current: limits.maximum, ..limits },
    );
    if limits.maximum.is_some_and(|max| max < 5000) {
        return skip("not allowed to open many files here");
    }
    let open: Vec<_> = (0..3000).map(|i| File::create(dir.path().join(i.to_string())).unwrap()).collect();
    drop(open);
}

#[test]
fn mapped_memory() {
    let dir = test_dir();
    let _daemon = Daemon::start(&[], dir.path());
    let path = dir.path().join("file");
    let mut content = text(500_000);
    fs::write(&path, &content).unwrap();
    let compress = || setxattr(&path, "user.squeezefs.compress", b"", XattrFlags::empty());
    wait_until("closed", || compress().is_ok());
    assert!(is_compressed(&path));
    let file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    // SAFETY: a fresh mapping of the length of the file, used only here
    unsafe {
        let (prot, len) = (libc::PROT_READ | libc::PROT_WRITE, content.len());
        let map = libc::mmap(std::ptr::null_mut(), len, prot, libc::MAP_SHARED, file.as_raw_fd(), 0);
        assert_ne!(map, libc::MAP_FAILED);
        drop(file);
        let bytes = std::slice::from_raw_parts_mut(map.cast::<u8>(), len);
        assert!(bytes == content);
        bytes[300_000..300_005].copy_from_slice(b"HELLO");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(compress(), Err(rustix::io::Errno::BUSY), "still in use without a descriptor");
        assert_eq!(libc::munmap(map, len), 0);
    }
    content[300_000..300_005].copy_from_slice(b"HELLO");
    wait_until("closed", || compress().is_ok());
    assert!(is_compressed(&path));
    assert!(fs::read(&path).unwrap() == content);
}

/// Runs `work` while the daemon is stopped. Returns whether it could finish.
fn works_without(daemon: &Daemon, work: impl FnOnce() + Send + 'static) -> bool {
    let pid = daemon.child.id() as i32;
    let signal = |signal| assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    signal(libc::SIGSTOP);
    let thread = std::thread::spawn(work);
    let end = std::time::Instant::now() + Duration::from_secs(2);
    while !thread.is_finished() && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let finished = thread.is_finished();
    signal(libc::SIGCONT);
    thread.join().unwrap();
    finished
}

fn can_be_direct(source: &Path) -> bool {
    const OVERLAY: i64 = 0x794c_7630;
    let allowed = std::env::var_os("SQUEEZEFS_TEST_PROGRAM").is_some() || rustix::process::geteuid().is_root();
    allowed && rustix::fs::statfs(source).unwrap().f_type as i64 != OVERLAY
}

#[test]
fn kernel_uses_plain_files_itself() {
    let source = test_dir();
    let can_be_direct = can_be_direct(source.path());
    let daemon = Daemon::start(&["--delay=0", "--idle-threshold=100"], source.path());
    let path = source.path().join("plain");
    let noise = random(3 << 20);
    let file = File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
    let content = noise.clone();
    // Before the first write the kernel asks once whether there are rights to take away
    file.write_all_at(b"first", 0).unwrap();
    let direct = works_without(&daemon, move || {
        file.write_all_at(&content, 0).unwrap();
        let mut back = vec![0; content.len()];
        file.read_exact_at(&mut back, 0).unwrap();
        assert!(back == content);
    });
    if can_be_direct {
        assert!(direct, "had to ask");
    } else {
        skip("direct access needs CAP_SYS_ADMIN, and no other layer below");
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), noise.len() as u64);
    assert!(fs::read(&path).unwrap() == noise);

    // What is written that way is noticed, and compressed when it is closed
    let mut file = File::options().append(true).open(&path).unwrap();
    file.write_all(&text(4 << 20)).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 7 << 20);
    drop(file);
    wait_until("compressed", || is_compressed(&path));
    wait_until("the kernel knows", || fs::metadata(&path).unwrap().blocks() * 512 < 5 << 20);
    let mut expected = noise;
    expected.extend(text(4 << 20));
    assert!(fs::read(&path).unwrap() == expected);
}

/// Runs a script as somebody who is neither the owner of a file nor root.
fn as_other(folder: &Path, script: &str) -> Command {
    let mut command = Command::new("setpriv");
    command
        .args(["--reuid=65534", "--regid=65534", "--clear-groups", "sh", "-c", script])
        // They may not be allowed to go through the folders above
        .current_dir(folder);
    command
}

#[test]
fn files_that_others_can_write_are_direct_too() {
    if !rustix::process::geteuid().is_root() {
        return skip("needs root");
    }
    let source = test_dir();
    let can_be_direct = can_be_direct(source.path());
    fs::set_permissions(source.path(), fs::Permissions::from_mode(0o755)).unwrap();
    // A program that tells with whose rights it runs
    let path = source.path().join("cat");
    fs::write(&path, fs::read("/usr/bin/cat").unwrap()).unwrap();
    // The usual rights of new files on many distributions, but for everybody
    let set = fs::set_permissions(&path, fs::Permissions::from_mode(0o777));
    let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    if set.is_err() || mode() != 0o777 || std::os::unix::fs::chown(&path, Some(1000), Some(1000)).is_err() {
        return skip("no permissions here");
    }
    let daemon = Daemon::start(&["--allow-other"], source.path());
    let file = File::options().append(true).open(&path).unwrap();
    let mut same = file.try_clone().unwrap();
    same.write_all(b"first").unwrap();
    let direct = works_without(&daemon, move || same.write_all(&[1; 100_000]).unwrap());
    if can_be_direct {
        assert!(direct, "had to ask");
    }
    drop((file, daemon));

    let _daemon = Daemon::start(&["--allow-other", "-o", "suid"], source.path());
    let effective = |status: &str| {
        let ids = status.lines().find_map(|line| line.strip_prefix("Uid:")).unwrap();
        ids.split_whitespace().nth(1).unwrap().to_string()
    };
    let user = || {
        let output = as_other(source.path(), "./cat /proc/self/status").output().unwrap();
        effective(&String::from_utf8(output.stdout).unwrap())
    };

    // Several times, because the kernel must learn of it between closing and starting
    for _ in 0..20 {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o777)).unwrap();
        // Has it open while it gets the right to run as its owner
        let script = "exec 3>>cat; echo open; read -r line; echo evil >&3; exec 3>&-; exec ./cat /proc/self/status";
        let mut other =
            as_other(source.path(), script).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut to, from) = (other.stdin.take().unwrap(), other.stdout.take().unwrap());
        let mut from = BufReader::new(from);
        let mut answer = String::new();
        from.read_line(&mut answer).unwrap();
        assert_eq!(answer, "open\n");
        // Old, so that the kernel may remember its attributes for long
        let old = SystemTime::now() - Duration::from_secs(1000);
        File::open(&path).unwrap().set_modified(old).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o6777)).unwrap();
        assert_eq!(mode(), 0o6777);
        writeln!(to, "write").unwrap();
        let mut status = String::new();
        from.read_to_string(&mut status).unwrap();
        assert!(other.wait().unwrap().success());
        let by = effective(&status);
        assert_eq!(by, "65534", "runs with the rights of the owner after somebody else wrote to it");
        assert_eq!(mode(), 0o777);
    }
    fs::set_permissions(&path, fs::Permissions::from_mode(0o6777)).unwrap();
    assert_eq!(user(), "1000", "the test does not notice anything otherwise");
}

#[test]
fn rights_go_when_others_write() {
    if !rustix::process::geteuid().is_root() {
        return skip("needs root");
    }
    let source = test_dir();
    let path = source.path().join("program");
    let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
    fs::set_permissions(source.path(), fs::Permissions::from_mode(0o755)).unwrap();
    // We take them away, or the kernel does
    for options in ["nosuid", "suid"] {
        let _daemon = Daemon::start(&["--allow-other", "-o", options], source.path());
        for script in [
            "echo more >> program",
            ": > program",
            "truncate -s 10 program",
            "fallocate -l 100000 program",
            "dd if=/dev/zero of=program bs=4096 count=3 conv=notrunc 2>/dev/null",
        ] {
            fs::write(&path, text(20_000)).unwrap();
            let set = fs::set_permissions(&path, fs::Permissions::from_mode(0o6777));
            if set.is_err() || mode() != 0o6777 {
                return skip("no permissions here");
            }
            assert!(as_other(source.path(), script).status().unwrap().success(), "{options}: {script}");
            assert_eq!(mode(), 0o777, "{options}: {script}");
        }
    }
}
