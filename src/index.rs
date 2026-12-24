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
const CHECKED_TITLE: &[u8] = b"# Files that squeezefs checked and left alone: size, modified, name\n";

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
}

/// The lists of one folder
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Index {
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
        let compressed = read_list(lower, folder, COMPRESSED)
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
                let (numbers, name) = fields(line, 2)?;
                Some((name, Checked { size: numbers[0].parse().ok()?, mtime: parse_time(&numbers[1])? }))
            })
            .collect();
        Index { compressed, checked }
    }

    pub fn save(&self, lower: &Lower, folder: &Path) -> io::Result<()> {
        if self.compressed.is_empty() && self.checked.is_empty() {
            lower.remove_lists(folder, &[COMPRESSED, CHECKED]);
            return Ok(());
        }
        let mut text = COMPRESSED_TITLE.to_vec();
        for (name, file) in &self.compressed {
            write!(text, "{}\t{}\t{}\t", file.size, file.stored, format_time(file.mtime))?;
            escape(name, &mut text);
        }
        write_list(lower, folder, COMPRESSED, &text)?;
        let mut text = CHECKED_TITLE.to_vec();
        for (name, file) in &self.checked {
            write!(text, "{}\t{}\t", file.size, format_time(file.mtime))?;
            escape(name, &mut text);
        }
        write_list(lower, folder, CHECKED, &text)
    }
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
    let temp = lower.temp(folder)?;
    (&temp.file).write_all(text)?;
    lower.swap_in(temp, &folder.join(HIDDEN).join(list)).map(drop)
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
    Some(OsString::from_vec(name))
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

    fn sample() -> Index {
        let mut index = Index::default();
        index
            .compressed
            .insert("notes.txt".into(), Compressed { size: 1048576, stored: 23144, mtime: (1766552000, 5) });
        index.checked.insert("photo.jpg".into(), Checked { size: 52000, mtime: (1766552001, 123456789) });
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
             1048576\t23144\t1766552000.000000005\tnotes.txt\n"
        );
        assert_eq!(
            read("checked"),
            "# Files that squeezefs checked and left alone: size, modified, name\n\
             52000\t1766552001.123456789\tphoto.jpg\n"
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
            index.checked.insert(name, Checked { size: 1, mtime: (-5, 0) });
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
            "nonsense\n1\t2\n\n52000\t1766552001.123456789\tphoto.jpg\n5\tx.y\tname\n7\t1.0\t",
        )
        .unwrap();
        let mut want = Index::default();
        want.checked.insert("photo.jpg".into(), Checked { size: 52000, mtime: (1766552001, 123456789) });
        assert_eq!(Index::load(&lower, here()), want);
    }

    #[test]
    fn empty_lists_leave_no_folder() {
        let dir = test_dir();
        let lower = Lower::open(dir.path()).unwrap();
        sample().save(&lower, here()).unwrap();
        Index::default().save(&lower, here()).unwrap();
        assert!(!dir.path().join(HIDDEN).exists());
        assert_eq!(Index::load(&lower, here()), Index::default());
    }
}
