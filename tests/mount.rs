//! What programs see in a mounted squeezefs.

mod common;

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::Path;
use std::time::{Duration, SystemTime};

use common::*;
use rustix::fs::{CWD, FallocateFlags, FileType, Mode, RenameFlags, XattrFlags};
use squeezefs::engine::Outcome;

#[test]
fn files_are_written_as_they_are() {
    let m = Mount::new();
    fs::write(m.at("file"), "hello").unwrap();
    OpenOptions::new().append(true).open(m.at("file")).unwrap().write_all(b" world").unwrap();
    assert_eq!(fs::read(m.at("file")).unwrap(), b"hello world");
    assert_eq!(fs::read(m.below("file")).unwrap(), b"hello world");
    fs::remove_file(m.at("file")).unwrap();
    assert_eq!(fs::read(m.at("file")).unwrap_err().kind(), ErrorKind::NotFound);
    assert!(!m.below("file").exists());
}

#[test]
fn compressed_file_looks_the_same() {
    let m = Mount::new();
    let content = text(3_000_000);
    fs::write(m.at("file"), &content).unwrap();
    let before = fs::metadata(m.at("file")).unwrap();
    assert_eq!(m.compress("file"), Outcome::Compressed);
    std::thread::sleep(Duration::from_millis(1100)); // Until the kernel asks again
    let after = fs::metadata(m.at("file")).unwrap();
    assert_eq!(
        (after.len(), after.ino(), after.mode(), after.mtime(), after.mtime_nsec()),
        (before.len(), before.ino(), before.mode(), before.mtime(), before.mtime_nsec())
    );
    assert!(fs::metadata(m.below("file")).unwrap().len() < 1_500_000);
    assert!(fs::read(m.at("file")).unwrap() == content);
    let file = File::open(m.at("file")).unwrap();
    let mut buf = [0; 100];
    for at in [0, 131_000, 1_234_567, 2_999_900] {
        file.read_exact_at(&mut buf, at).unwrap();
        assert!(buf[..] == content[at as usize..at as usize + 100]);
    }
    assert_eq!(file.read_at(&mut buf, 2_999_950).unwrap(), 50);
    assert_eq!(file.read_at(&mut buf, 3_000_000).unwrap(), 0);
}

#[test]
fn old_files_are_readable_after_a_new_mount() {
    let m = Mount::new();
    let content = text(500_000);
    m.put_compressed("file", &content);
    let dirs = m.unmount();
    let list = fs::read_to_string(dirs[0].path().join(".squzefs/compressed")).unwrap();
    assert!(list.contains("\tfile\n"), "saved at unmount: {list}");
    let mut dirs = dirs.into_iter();
    let m = Mount::in_place(dirs.next().unwrap());
    assert_eq!(names(&m.at(".")), ["file"]);
    assert_eq!(fs::metadata(m.at("file")).unwrap().len(), 500_000);
    assert!(fs::read(m.at("file")).unwrap() == content);
}

#[test]
fn compressed_file_can_be_changed() {
    let m = Mount::new();
    let mut content = text(500_000);
    m.put_compressed("file", &content);
    let file = OpenOptions::new().read(true).write(true).open(m.at("file")).unwrap();
    file.write_all_at(b"HELLO", 1000).unwrap();
    content[1000..1005].copy_from_slice(b"HELLO");
    OpenOptions::new().append(true).open(m.at("file")).unwrap().write_all(b"END").unwrap();
    content.extend(b"END");
    file.sync_all().unwrap();
    assert!(fs::read(m.at("file")).unwrap() == content);
    assert!(fs::read(m.below("file")).unwrap() == content);
}

#[test]
fn truncating_sets_size_and_time() {
    let m = Mount::new();
    let old = SystemTime::now() - Duration::from_secs(1000);
    for content in [text(500_000), Vec::new()] {
        fs::write(m.at("file"), &content).unwrap();
        File::options().write(true).open(m.at("file")).unwrap().set_modified(old).unwrap();
        m.compress("file");
        File::create(m.at("file")).unwrap();
        let meta = fs::metadata(m.at("file")).unwrap();
        assert_eq!(meta.len(), 0);
        assert!(meta.modified().unwrap() > old + Duration::from_secs(900));
    }
    m.put_compressed("file", &text(500_000));
    let file = OpenOptions::new().write(true).open(m.at("file")).unwrap();
    file.set_len(100).unwrap();
    assert!(fs::read(m.at("file")).unwrap() == text(500_000)[..100]);
}

#[test]
fn hidden_folder_is_not_shown() {
    let m = Mount::new();
    m.put_compressed("file", &text(500_000));
    fs::create_dir(m.at("sub")).unwrap();
    m.put_compressed("sub/file", &text(500_000));
    m.engine.save_lists();
    assert!(m.below(".squzefs/compressed").exists());
    assert!(m.below("sub/.squzefs/compressed").exists());
    assert_eq!(names(&m.at(".")), ["file", "sub"]);
    assert_eq!(names(&m.at("sub")), ["file"]);
    assert!(!m.at(".squzefs").exists());
    assert!(!m.at("sub/.squzefs/compressed").exists());
    assert_eq!(fs::create_dir(m.at("sub/.squzefs")).unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert_eq!(fs::rename(m.at("file"), m.at(".squzefs")).unwrap_err().kind(), ErrorKind::PermissionDenied);
}

#[test]
fn hidden_folder_does_not_keep_folders_alive() {
    let m = Mount::new();
    for name in ["a", "b", "c"] {
        fs::create_dir(m.at(name)).unwrap();
        m.put_compressed(&format!("{name}/file"), &text(500_000));
    }
    m.engine.save_lists();
    assert_eq!(fs::remove_dir(m.at("a")).unwrap_err().kind(), ErrorKind::DirectoryNotEmpty);
    assert!(m.below("a/.squzefs/compressed").exists());
    fs::remove_file(m.at("a/file")).unwrap();
    fs::remove_dir(m.at("a")).unwrap();
    assert!(!m.below("a").exists());
    // A folder can be renamed over an empty one
    assert_eq!(fs::rename(m.at("c"), m.at("b")).unwrap_err().kind(), ErrorKind::DirectoryNotEmpty);
    fs::remove_file(m.at("b/file")).unwrap();
    fs::rename(m.at("c"), m.at("b")).unwrap();
    assert!(fs::read(m.at("b/file")).unwrap() == text(500_000));
    fs::remove_dir_all(m.at("b")).unwrap();
    m.engine.save_lists();
    assert_eq!(names(&m.at(".")), Vec::<String>::new());
}

#[test]
fn folder_keeps_its_time_when_files_are_compressed() {
    let m = Mount::new();
    fs::create_dir(m.at("sub")).unwrap();
    fs::write(m.at("sub/file"), text(500_000)).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    File::open(m.at("sub")).unwrap().set_modified(old).unwrap();
    m.compress("sub/file");
    m.engine.save_lists();
    assert!(m.is_compressed("sub/file"));
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(fs::metadata(m.at("sub")).unwrap().modified().unwrap(), old);
}

#[test]
fn large_folders() {
    let m = Mount::new();
    for i in 0..1500 {
        fs::write(m.at(&format!("a rather long name for a file {i:04}")), "x").unwrap();
    }
    let found = names(&m.at("."));
    assert_eq!(found.len(), 1500);
    assert_eq!(found[1499], "a rather long name for a file 1499");
    // The same handle again after something changed
    let folder = File::open(m.at(".")).unwrap();
    let mut list = rustix::fs::Dir::read_from(&folder).unwrap();
    assert_eq!(list.by_ref().count(), 1502);
    fs::remove_file(m.at(&found[0])).unwrap();
    list.rewind();
    assert_eq!(list.count(), 1501);
}

#[test]
fn folder_entries_have_types_and_numbers() {
    let m = Mount::new();
    fs::write(m.at("file"), "x").unwrap();
    fs::create_dir(m.at("dir")).unwrap();
    for entry in fs::read_dir(m.at(".")).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(entry.file_type().unwrap().is_dir(), entry.file_name() == "dir");
        assert_eq!(std::os::unix::fs::DirEntryExt::ino(&entry), entry.metadata().unwrap().ino());
    }
}

#[test]
fn renames() {
    let m = Mount::new();
    let read = |name: &str| fs::read_to_string(m.at(name)).unwrap();
    fs::write(m.at("a"), "a").unwrap();
    fs::write(m.at("b"), "b").unwrap();
    fs::rename(m.at("a"), m.at("b")).unwrap();
    assert_eq!((read("b"), m.at("a").exists()), ("a".into(), false));
    fs::create_dir_all(m.at("dir/sub")).unwrap();
    fs::rename(m.at("b"), m.at("dir/sub/c")).unwrap();
    fs::rename(m.at("dir"), m.at("other")).unwrap();
    assert_eq!(read("other/sub/c"), "a");
    fs::write(m.at("d"), "d").unwrap();
    let rename = |a: &str, b: &str, flags| rustix::fs::renameat_with(CWD, m.at(a), CWD, m.at(b), flags);
    if let Err(error) = rename("d", "e", RenameFlags::NOREPLACE) {
        return skip(&format!("no rename flags here: {error}"));
    }
    assert_eq!(rename("e", "other/sub/c", RenameFlags::NOREPLACE), Err(rustix::io::Errno::EXIST));
    if rename("e", "other/sub/c", RenameFlags::EXCHANGE).is_err() {
        return skip("cannot exchange files here");
    }
    assert_eq!((read("e"), read("other/sub/c")), ("a".into(), "d".into()));
}

#[test]
fn links() {
    let m = Mount::new();
    let content = text(500_000);
    m.put_compressed("file", &content);
    if symlink("file", m.at("soft")).is_err() {
        return skip("no links here");
    }
    assert_eq!(fs::read_link(m.at("soft")).unwrap(), Path::new("file"));
    assert!(fs::symlink_metadata(m.at("soft")).unwrap().is_symlink());
    fs::hard_link(m.at("file"), m.at("hard")).unwrap();
    let (a, b) = (fs::metadata(m.at("file")).unwrap(), fs::metadata(m.at("hard")).unwrap());
    assert_eq!((a.ino(), a.nlink()), (b.ino(), 2));
    OpenOptions::new().append(true).open(m.at("hard")).unwrap().write_all(b"END").unwrap();
    assert!(fs::read(m.at("soft")).unwrap() == [&content[..], b"END"].concat());
}

#[test]
fn deleted_open_file() {
    let m = Mount::new();
    let mut content = text(500_000);
    m.put_compressed("file", &content);
    let mut file = OpenOptions::new().read(true).write(true).open(m.at("file")).unwrap();
    fs::remove_file(m.at("file")).unwrap();
    file.write_all(b"HELLO").unwrap();
    content[..5].copy_from_slice(b"HELLO");
    file.set_len(400_000).unwrap();
    let mut got = Vec::new();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_to_end(&mut got).unwrap();
    assert!(got == content[..400_000]);
    assert_eq!(file.metadata().unwrap().len(), 400_000);
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567_890);
    file.set_modified(time).unwrap();
    assert_eq!(file.metadata().unwrap().modified().unwrap(), time);
}

#[test]
fn permissions_and_times() {
    let m = Mount::new();
    m.put_compressed("file", &text(500_000));
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567_890);
    File::open(m.at("file")).unwrap().set_modified(time).unwrap();
    assert_eq!(fs::metadata(m.at("file")).unwrap().modified().unwrap(), time);
    assert!(m.is_compressed("file"));
    // vfat ignores this without an error
    fs::write(m.below("probe"), "").unwrap();
    let _ = fs::set_permissions(m.below("probe"), fs::Permissions::from_mode(0o640));
    if fs::metadata(m.below("probe")).unwrap().mode() & 0o7777 != 0o640 {
        return skip("no permissions here");
    }
    fs::set_permissions(m.at("file"), fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(fs::metadata(m.at("file")).unwrap().mode() & 0o7777, 0o640);
    assert_eq!(fs::metadata(m.below("file")).unwrap().mode() & 0o7777, 0o640);
    let made = OpenOptions::new().write(true).create_new(true).mode(0o444).open(m.at("read-only")).unwrap();
    (&made).write_all(b"x").unwrap();
    assert_eq!(made.metadata().unwrap().mode() & 0o777, 0o444);
}

#[test]
fn extended_attributes() {
    let m = Mount::new();
    m.put_compressed("file", &text(500_000));
    let path = m.at("file");
    let get = |name: &str| {
        let mut buf = vec![0; 1000];
        rustix::fs::getxattr(&path, name, &mut buf).map(|n| String::from_utf8(buf[..n].to_vec()).unwrap())
    };
    let stored = fs::metadata(m.below("file")).unwrap().len();
    assert_eq!(get("user.squeezefs.stored").unwrap(), stored.to_string());
    if rustix::fs::setxattr(&path, "user.color", b"red", XattrFlags::empty()).is_err() {
        return skip("no extended attributes here");
    }
    assert!(m.is_compressed("file"));
    assert_eq!(get("user.color").unwrap(), "red");
    OpenOptions::new().append(true).open(&path).unwrap().write_all(b"END").unwrap();
    assert_eq!(get("user.color").unwrap(), "red");
    assert_eq!(get("user.squeezefs.stored"), Err(rustix::io::Errno::NODATA));
    let mut buf = vec![0; 1000];
    let n = rustix::fs::listxattr(&path, &mut buf).unwrap();
    assert!(!String::from_utf8_lossy(&buf[..n]).contains("squeezefs"));
    rustix::fs::removexattr(&path, "user.color").unwrap();
    assert_eq!(get("user.color"), Err(rustix::io::Errno::NODATA));
}

#[test]
fn compress_on_demand() {
    let m = Mount::new();
    fs::write(m.at("file"), text(500_000)).unwrap();
    wait_until("queued", || {
        let mut buf = [0; 20];
        let n = rustix::fs::getxattr(m.at("."), "user.squeezefs.queue", &mut buf).unwrap();
        &buf[..n] == b"1"
    });
    let run = || rustix::fs::setxattr(m.at("file"), "user.squeezefs.compress", b"", XattrFlags::empty());
    let open = File::open(m.at("file")).unwrap();
    assert_eq!(run(), Err(rustix::io::Errno::BUSY));
    drop(open);
    wait_until("compressed", || run().is_ok());
    assert!(m.is_compressed("file"));
}

#[test]
fn holes() {
    let m = Mount::new();
    let mut content = vec![0; 3_000_000];
    content[2_000_000..2_500_000].copy_from_slice(&text(500_000));
    let file = File::create_new(m.at("file")).unwrap();
    file.write_all_at(&content[2_000_000..2_500_000], 2_000_000).unwrap();
    file.set_len(3_000_000).unwrap();
    drop(file);
    assert_eq!(m.compress("file"), Outcome::Compressed);
    let file = File::open(m.at("file")).unwrap();
    // It is allowed to say that there are no holes
    assert_eq!(rustix::fs::seek(&file, rustix::fs::SeekFrom::Data(5)).unwrap(), 5);
    assert_eq!(rustix::fs::seek(&file, rustix::fs::SeekFrom::Hole(5)).unwrap(), 3_000_000);
    assert!(rustix::fs::seek(&file, rustix::fs::SeekFrom::Data(3_000_000)).is_err());
    assert!(fs::read(m.at("file")).unwrap() == content);
}

#[test]
fn reserving_space() {
    let m = Mount::new();
    m.put_compressed("file", &text(500_000));
    let file = OpenOptions::new().write(true).open(m.at("file")).unwrap();
    if rustix::fs::fallocate(&file, FallocateFlags::empty(), 0, 600_000).is_err() {
        return skip("cannot reserve space here");
    }
    assert_eq!(file.metadata().unwrap().len(), 600_000);
    assert!(fs::read(m.at("file")).unwrap()[..500_000] == text(500_000));
}

#[test]
fn special_files() {
    let m = Mount::new();
    if rustix::fs::mknodat(CWD, m.at("pipe"), FileType::Fifo, Mode::RWXU, 0).is_err() {
        return skip("no special files here");
    }
    assert!(std::os::unix::fs::FileTypeExt::is_fifo(&fs::metadata(m.at("pipe")).unwrap().file_type()));
    assert_eq!(m.compress("pipe"), Outcome::Skipped);
}

#[test]
fn file_created_for_reading_is_not_stuck() {
    let m = Mount::new();
    let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CREATE;
    drop(rustix::fs::open(m.at("file"), flags, Mode::RUSR | Mode::WUSR).unwrap());
    fs::write(m.at("file"), text(500_000)).unwrap();
    assert_eq!(m.compress("file"), Outcome::Compressed);
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(fs::metadata(m.at("file")).unwrap().len(), 500_000);
}

#[test]
fn free_space_is_that_of_the_source() {
    let m = Mount::new();
    let (a, b) = (rustix::fs::statvfs(m.at(".")).unwrap(), rustix::fs::statvfs(m.below(".")).unwrap());
    assert_eq!((a.f_blocks, a.f_frsize), (b.f_blocks, b.f_frsize));
}

#[test]
fn many_readers_at_once() {
    let m = Mount::new();
    let content = text(2_000_000);
    m.put_compressed("file", &content);
    std::thread::scope(|scope| {
        for t in 0..8usize {
            let (m, content) = (&m, &content);
            scope.spawn(move || {
                let file = File::open(m.at("file")).unwrap();
                let mut buf = vec![0; 5000];
                for i in 0..300usize {
                    let at = (t * 7919 + i * 104_729) % (content.len() - buf.len());
                    file.read_exact_at(&mut buf, at as u64).unwrap();
                    assert!(buf == content[at..at + buf.len()]);
                }
            });
        }
    });
}

#[test]
fn mounted_over_itself() {
    let source = test_dir();
    fs::write(source.path().join("old"), text(500_000)).unwrap();
    let m = Mount::in_place(source);
    assert_eq!(names(&m.at(".")), ["old"]);
    assert_eq!(m.compress("old"), Outcome::Compressed);
    fs::write(m.at("new"), "new").unwrap();
    assert!(fs::read(m.at("old")).unwrap() == text(500_000));
    let dirs = m.unmount();
    let old = File::open(dirs[0].path().join("old")).unwrap();
    assert_eq!(squeezefs::format::logical_size(&old).unwrap(), Some(500_000));
    assert_eq!(fs::read(dirs[0].path().join("new")).unwrap(), b"new");
}
