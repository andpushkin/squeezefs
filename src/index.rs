//! The lists in the hidden folder of each folder: which files are compressed, and which were
//! checked and are not worth it.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use rustix::fs::OFlags;

use crate::lower::{HIDDEN, Lower, Time};

const COMPRESSED: &str = "compressed";
const CHECKED: &str = "checked";
const COMPRESSED_TITLE: &[u8] = b"# Files that squeezefs compressed: size, stored size, modified, name\n";
const CHECKED_TITLE: &[u8] = b"# Files that squeezefs checked and left alone: size, modified, hash, name\n";

/// A file that must be unpacked before use
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compressed {
    pub size: u64,
    /// The size it takes in the source directory
    pub stored: u64,
    pub mtime: Time,
}

/// A file that is not worth compressing
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked {
    pub size: u64,
    pub mtime: Time,
    /// See `policy::Samples`
    pub hash: u64,
}

impl Checked {
    pub fn is_current(&self, size: u64, mtime: Time) -> bool {
        (self.size, self.mtime) == (size, mtime)
    }

    /// The file was changed. Perhaps it has the same content again, then the hash still tells.
    pub fn outdated(self) -> Checked {
        // Empty files are never checked
        Checked { size: 0, mtime: (0, 0), ..self }
    }
}

/// The lists of one folder
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Index {
    /// Files that are not in `compressed` are plain, there is no need to look at them
    pub complete: bool,
    pub compressed: BTreeMap<OsString, Compressed>,
    pub checked: BTreeMap<OsString, Checked>,
}

impl Index {
    /// Lists that are missing or damaged count as empty: the files themselves tell the same.
    pub fn load(lower: &Lower, folder: &Path) -> Index {
        let fields = |line: &[u8], count| -> Option<(Vec<String>, OsString)> {
            let mut parts = line.splitn(count + 1, |byte| *byte == b'\t');
            let numbers = parts
                .by_ref()
                .take(count)
                .map(|field| String::from_utf8(field.to_vec()).ok())
                .collect::<Option<_>>()?;
            let name = parts.next().filter(|name| !name.is_empty())?;
            Some((numbers, unescape(name)?))
        };
        let text = read_list(lower, folder, COMPRESSED);
        let compressed: BTreeMap<_, _> = text
            .split(|byte| *byte == b'\n')
            .filter_map(|line| {
                let (numbers, name) = fields(line, 3)?;
                let size = numbers[0].parse().ok()?;
                let stored = numbers[1].parse().ok()?;
                Some((name, Compressed { size, stored, mtime: parse_time(&numbers[2])? }))
            })
            .collect();
        let checked = read_list(lower, folder, CHECKED)
            .split(|byte| *byte == b'\n')
            .filter_map(|line| {
                let (numbers, name) = fields(line, 3)?;
                let size = numbers[0].parse().ok()?;
                let hash = u64::from_str_radix(&numbers[2], 16).ok()?;
                Some((name, Checked { size, mtime: parse_time(&numbers[1])?, hash }))
            })
            .collect();
        // The number shows whether all of it arrived on the disk
        let complete = text.ends_with(complete_mark(compressed.len()).as_bytes());
        Index { complete, compressed, checked }
    }

    /// Returns whether what is saved now says that it is complete.
    pub fn save(&self, lower: &Lower, folder: &Path) -> io::Result<bool> {
        if self.compressed.is_empty() && self.checked.is_empty() && !lower.has_files(folder) {
            lower.remove_lists(folder, &[COMPRESSED, CHECKED]);
            return Ok(false);
        }
        let mut text = COMPRESSED_TITLE.to_vec();
        for (name, file) in &self.compressed {
            write!(text, "{}\t{}\t{}\t", file.size, file.stored, format_time(file.mtime))?;
            escape(name, &mut text);
        }
        if self.complete {
            text.extend_from_slice(complete_mark(self.compressed.len()).as_bytes());
        }
        write_list(lower, folder, COMPRESSED, &text)?;
        if self.checked.is_empty() {
            lower.remove_if_exists(&folder.join(HIDDEN).join(CHECKED))?;
            return Ok(self.complete);
        }
        let mut text = CHECKED_TITLE.to_vec();
        for (name, file) in &self.checked {
            write!(text, "{}\t{}\t{:016x}\t", file.size, format_time(file.mtime), file.hash)?;
            escape(name, &mut text);
        }
        write_list(lower, folder, CHECKED, &text)?;
        Ok(self.complete)
    }

    /// Makes sure that nobody takes the saved list for complete, also after a crash.
    pub fn take_back(lower: &Lower, folder: &Path) -> io::Result<()> {
        lower.hidden_dir(folder)?;
        let hidden = folder.join(HIDDEN);
        lower.remove_if_exists(&hidden.join(COMPRESSED))?;
        lower.sync_folder(&hidden)?;
        lower.sync_folder(folder)
    }
}

/// The last line of a complete list
fn complete_mark(files: usize) -> String {
    format!("# Complete: {files}, all other files are plain\n")
}

fn read_list(lower: &Lower, folder: &Path, list: &str) -> Vec<u8> {
    let mut text = Vec::new();
    if let Ok(mut file) = lower.open_file(&folder.join(HIDDEN).join(list), OFlags::RDONLY)
        && let Err(error) = file.read_to_end(&mut text)
    {
        log::warn!("cannot read the list {list} of {}: {error}", folder.display());
    }
    text
}

fn write_list(lower: &Lower, folder: &Path, list: &str, text: &[u8]) -> io::Result<()> {
    lower.hidden_dir(folder)?;
    let mut temp = lower.temp(folder)?;
    (&temp.file).write_all(text)?;
    lower.swap_in(&mut temp, &folder.join(HIDDEN).join(list))
}

fn format_time((seconds, nanos): Time) -> String {
    format!("{seconds}.{nanos:09}")
}

fn parse_time(text: &str) -> Option<Time> {
    let (seconds, nanos) = text.split_once('.')?;
    Some((seconds.parse().ok()?, nanos.parse().ok()?))
}

/// Writes a name and ends the line.
fn escape(name: &OsStr, out: &mut Vec<u8>) {
    for byte in name.as_bytes() {
        match byte {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            _ => out.push(*byte),
        }
    }
    out.push(b'\n');
}

fn unescape(text: &[u8]) -> Option<OsString> {
    let mut name = Vec::with_capacity(text.len());
    let mut bytes = text.iter();
    while let Some(byte) = bytes.next() {
        name.push(match byte {
            b'\\' => match bytes.next()? {
                b't' => b'\t',
                b'n' => b'\n',
                b'\\' => b'\\',
                _ => return None,
            },
            _ => *byte,
        });
    }
    // Impossible in a name, but common in damaged files
    (!name.contains(&0) && !name.contains(&b'/')).then(|| OsString::from_vec(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;

    fn here() -> &'static Path {
        Path::new(".")
    }

    fn photo() -> Checked {
        Checked { size: 52000, mtime: (1766552001, 123456789), hash: 0x00c0_ffee_0000_0001 }
    }

    fn sample() -> Index {
        let mut index = Index { complete: true, ..Index::default() };
        index
            .compressed
            .insert("notes.txt".into(), Compressed { size: 1048576, stored: 23144, mtime: (1766552000, 5) });
        index.checked.insert("photo.jpg".into(), photo());
        index
    }

    #[test]
    fn lists_are_readable_text() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        sample().save(&lower, here()).unwrap();
        let read = |name| fs::read_to_string(dir.path().join(".squzefs").join(name)).unwrap();
        assert_eq!(
            read("compressed"),
            "# Files that squeezefs compressed: size, stored size, modified, name\n\
             1048576\t23144\t1766552000.000000005\tnotes.txt\n\
             # Complete: 1, all other files are plain\n"
        );
        assert_eq!(
            read("checked"),
            "# Files that squeezefs checked and left alone: size, modified, hash, name\n\
             52000\t1766552001.123456789\t00c0ffee00000001\tphoto.jpg\n"
        );
    }

    #[test]
    fn lists_survive_reload() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        sample().save(&lower, here()).unwrap();
        assert_eq!(Index::load(&lower, here()), sample());
    }

    #[test]
    fn strange_names_survive() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        let mut index = Index::default();
        for name in [&b"a\tb"[..], b"a\nb", b"a\\nb", b"\xff\xfe", b" ", b"# x", b"\\"] {
            let name = OsString::from_vec(name.to_vec());
            index.checked.insert(name, Checked { size: 1, mtime: (-5, 0), hash: u64::MAX });
        }
        index.save(&lower, here()).unwrap();
        assert_eq!(Index::load(&lower, here()), index);
    }

    #[test]
    fn broken_lines_are_skipped() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        fs::create_dir(dir.path().join(HIDDEN)).unwrap();
        fs::write(
            dir.path().join(HIDDEN).join("checked"),
            // The last but one is from before there was a hash
            "nonsense\n1\t2\n\n52000\t1766552001.123456789\tc0ffee00000001\tphoto.jpg\n5\tx.y\t1\tname\n\
             6\t1.0\told.jpg\n7\t1.0\t1\t",
        )
        .unwrap();
        let mut want = Index::default();
        want.checked.insert("photo.jpg".into(), photo());
        assert_eq!(Index::load(&lower, here()), want);
    }

    #[test]
    fn empty_lists_leave_no_folder() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        sample().save(&lower, here()).unwrap();
        let empty = Index { complete: true, ..Index::default() };
        assert!(!empty.save(&lower, here()).unwrap());
        assert!(!dir.path().join(HIDDEN).exists());
        // Unless there are files that need not be looked at again
        fs::write(dir.path().join("plain"), "").unwrap();
        assert!(empty.save(&lower, here()).unwrap());
        assert_eq!(Index::load(&lower, here()), empty);
    }

    #[test]
    fn complete_only_if_that_is_certain() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        let is_complete = || Index::load(&lower, here()).complete;
        assert!(!is_complete(), "lists can be lost");
        fs::write(dir.path().join("plain"), "").unwrap();
        assert!(sample().save(&lower, here()).unwrap());
        assert!(is_complete());

        let path = dir.path().join(HIDDEN).join(COMPRESSED);
        let text = fs::read_to_string(&path).unwrap();
        let line = text.lines().nth(1).unwrap();
        for damaged in [text.replace(line, ""), text.replace("notes", "\0\0\0\t\0"), text[..text.len() - 5].to_string()] {
            fs::write(&path, &damaged).unwrap();
            assert!(!is_complete(), "{damaged}");
        }
        fs::write(&path, &text).unwrap();
        assert!(is_complete());

        Index::take_back(&lower, here()).unwrap();
        assert!(!is_complete());
        for mut index in [sample(), Index::default()] {
            index.complete = false;
            assert!(!index.save(&lower, here()).unwrap());
            assert_eq!(Index::load(&lower, here()), index);
        }
    }

    #[test]
    fn first_compressed_file_is_announced() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        Index::take_back(&lower, here()).unwrap();
        assert!(!Index::load(&lower, here()).complete);
    }
}
