//! The format of a compressed file: a zstd stream in the zstd seekable format.
//!
//! | header, 32 bytes | one zstd frame per 128 KiB piece | seek table |
//!
//! Header and seek table are skippable frames, so `zstd -d` unpacks the file.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use zstd::bulk::{Compressor, Decompressor};
use zstd::zstd_safe::{CParameter, compress_bound};

use crate::crew::Crew;

/// Bytes of the original file in one zstd frame
pub const CHUNK: usize = 1 << CHUNK_LOG;
const CHUNK_LOG: u8 = 17;

pub const HEADER_LEN: usize = 32;
const HEADER_MAGIC: u32 = 0x184D_2A5C;
const SIGNATURE: &[u8; 8] = b"SQUEEZFS";
const VERSION: u8 = 1;

const TABLE_MAGIC: u32 = 0x184D_2A5E;
const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;
const FOOTER_LEN: usize = 9;

/// Unpacked pieces kept in memory for all open files together (8 MiB)
const CACHED_CHUNKS: usize = 64;
/// How many pieces are unpacked before a program asks for them (1 MiB)
const AHEAD: usize = 8;
/// How many compressed pieces may wait for one before them (8 MiB at most)
const MOST_EARLY: usize = 64;
/// So many pieces must be left for a thread before it is started. It needs time to get ready.
const SHARE: usize = 4;
/// The same for unpacking, which is several times faster
const SHARE_UNPACK: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub enum Packed {
    /// The size of the compressed file
    Done(u64),
    /// It would be larger than the limit
    TooBig,
    Stopped,
}

fn header(size: u64) -> [u8; HEADER_LEN] {
    let mut h = [0; HEADER_LEN];
    h[0..4].copy_from_slice(&HEADER_MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&(HEADER_LEN as u32 - 8).to_le_bytes());
    h[8..16].copy_from_slice(SIGNATURE);
    h[16] = VERSION;
    h[17] = CHUNK_LOG;
    h[24..32].copy_from_slice(&size.to_le_bytes());
    h
}

/// The size of the original if this is a compressed file
pub fn logical_size(file: &File) -> io::Result<Option<u64>> {
    let mut h = [0; HEADER_LEN];
    if read_up_to(file, &mut h, 0)? < HEADER_LEN {
        return Ok(None);
    }
    let size = u64::from_le_bytes(h[24..32].try_into().unwrap());
    Ok((h == header(size) && size <= i64::MAX as u64).then_some(size))
}

/// Reads until the buffer is full or the file ends.
pub fn read_up_to(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Why a file could not be overwritten
#[derive(Debug)]
pub struct NotOverwritten {
    pub error: io::Error,
    /// It has neither the old nor the new content. Otherwise it is as it was, except for its times.
    pub damaged: bool,
}

/// Gives a file the content of another one without replacing it, durably.
pub fn overwrite(from: &File, to: &File) -> Result<(), NotOverwritten> {
    let copy = |start: u64, end: u64| -> io::Result<()> {
        let mut buf = vec![0; CHUNK];
        let mut at = start;
        while at < end {
            let len = (end - at).min(CHUNK as u64) as usize;
            if read_up_to(from, &mut buf[..len], at)? < len {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            to.write_all_at(&buf[..len], at)?;
            at += len as u64;
        }
        Ok(())
    };
    let unchanged = |error| NotOverwritten { error, damaged: false };
    let new = from.metadata().map_err(unchanged)?.len();
    let old = to.metadata().map_err(unchanged)?.len();
    // The disk may be full. So what needs more room comes first, behind the old content. Only
    // copy-on-write filesystems need some for the rest too.
    if new > old
        && let Err(error) = copy(old, new).and_then(|()| to.sync_data())
    {
        return Err(NotOverwritten { error, damaged: to.set_len(old).is_err() });
    }
    // The header comes last. Until then a compressed file says that it is one, so that whoever
    // reads it gets an error and not a mix.
    let header = HEADER_LEN as u64;
    let rest = || {
        copy(header, new.min(old))?;
        if new < old {
            to.set_len(new)?;
        }
        to.sync_data()?;
        copy(0, new.min(header))?;
        to.sync_data()
    };
    rest().map_err(|error| NotOverwritten { error, damaged: true })
}

/// The part of a compressed file that is ready, while several threads work on it
struct Output {
    /// Pieces that were finished before one that comes earlier in the file, with their original size
    early: BTreeMap<usize, (Vec<u8>, usize)>,
    /// The next piece, and where it goes
    next: usize,
    end: u64,
    table: Vec<u8>,
    too_big: bool,
    ended: bool,
}

impl Output {
    fn add_frame(&mut self, stored: usize, unpacked: usize) {
        self.table.extend_from_slice(&(stored as u32).to_le_bytes());
        self.table.extend_from_slice(&(unpacked as u32).to_le_bytes());
        self.end += stored as u64;
    }

    fn tail_len(&self) -> usize {
        8 + self.table.len() + FOOTER_LEN
    }

    /// Adds a piece. Returns what can be written now, and where. `None` if it gets too big.
    fn add(&mut self, index: usize, out: Vec<u8>, unpacked: usize, limit: u64) -> Option<Vec<(u64, Vec<u8>)>> {
        self.early.insert(index, (out, unpacked));
        let mut ready = Vec::new();
        while let Some((out, unpacked)) = self.early.remove(&self.next) {
            let at = self.end;
            self.add_frame(out.len(), unpacked);
            if self.end + self.tail_len() as u64 > limit {
                self.too_big = true;
                return None;
            }
            self.next += 1;
            ready.push((at, out));
        }
        Some(ready)
    }
}

fn compress_piece(plain: &[u8], level: i32) -> io::Result<Vec<u8>> {
    thread_local! {
        static ZSTD: RefCell<Option<(i32, Compressor<'static>)>> = const { RefCell::new(None) };
    }
    ZSTD.with_borrow_mut(|zstd| {
        if zstd.as_ref().is_none_or(|(before, _)| *before != level) {
            let mut new = Compressor::new(level)?;
            new.set_parameter(CParameter::ChecksumFlag(true))?;
            *zstd = Some((level, new));
        }
        let mut out = Vec::with_capacity(compress_bound(plain.len()));
        zstd.as_mut().unwrap().1.compress_to_buffer(plain, &mut out)?;
        Ok(out)
    })
}

/// Writes a compressed copy of `src` to the empty file `dst`.
///
/// `go_on` is asked before every piece and may wait.
pub fn pack(
    src: &File,
    dst: &File,
    level: i32,
    limit: u64,
    crew: &Crew,
    go_on: &mut (dyn FnMut() -> bool + Send),
) -> io::Result<Packed> {
    let size = src.metadata()?.len();
    dst.write_all_at(&header(size), 0)?;
    let mut output =
        Output { early: BTreeMap::new(), next: 0, end: 0, table: Vec::new(), too_big: false, ended: false };
    output.add_frame(HEADER_LEN, 0);
    let output = Mutex::new(output);
    let written = Condvar::new();

    let piece = |index: usize| {
        let at = index as u64 * CHUNK as u64;
        let mut plain = vec![0; (size - at).min(CHUNK as u64) as usize];
        if read_up_to(src, &mut plain, at)? != plain.len() {
            // The file became shorter
            return Ok(false);
        }
        let out = compress_piece(&plain, level)?;
        let Some(ready) = output.lock().unwrap().add(index, out, plain.len(), limit) else { return Ok(false) };
        written.notify_all();
        for (at, out) in ready {
            dst.write_all_at(&out, at)?;
        }
        Ok(true)
    };
    let work = |index: usize| {
        let result = piece(index);
        if !matches!(result, Ok(true)) {
            output.lock().unwrap().ended = true;
            written.notify_all();
        }
        result
    };
    let mut go_on = || {
        // One slow thread must not make the others fill the memory
        let full = |output: &mut Output| output.early.len() >= MOST_EARLY && !output.ended;
        drop(written.wait_while(output.lock().unwrap(), full).unwrap());
        go_on()
    };
    let all = crew.each(size.div_ceil(CHUNK as u64) as usize, SHARE, &mut go_on, &work)?;
    let output = output.into_inner().unwrap();
    if output.too_big {
        return Ok(Packed::TooBig);
    }
    if !all {
        return Ok(Packed::Stopped);
    }

    let mut tail = Vec::with_capacity(output.tail_len());
    tail.extend_from_slice(&TABLE_MAGIC.to_le_bytes());
    tail.extend_from_slice(&((output.table.len() + FOOTER_LEN) as u32).to_le_bytes());
    tail.extend_from_slice(&output.table);
    tail.extend_from_slice(&((output.table.len() / 8) as u32).to_le_bytes());
    tail.push(0);
    tail.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());
    dst.write_all_at(&tail, output.end)?;
    Ok(Packed::Done(output.end + tail.len() as u64))
}

/// Random access to a compressed file
pub struct Reader {
    id: u64,
    file: File,
    size: u64,
    /// Where each piece begins in the file, and the end of the last one
    offsets: Vec<u64>,
    /// The piece after the last one that was read, and up to where pieces were prepared
    next: AtomicUsize,
    prepared: AtomicUsize,
}

/// An unpacked piece. Locked while it is being unpacked, so that others wait for the result.
type Slot = Arc<Mutex<Option<Arc<Vec<u8>>>>>;
/// Reader, index of the piece, and the piece. The one that was used last is first.
type CachedChunk = (u64, usize, Slot);
static CACHE: Mutex<VecDeque<CachedChunk>> = Mutex::new(VecDeque::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn damaged(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("damaged compressed file: {what}"))
}

impl Reader {
    /// `None` if the file is not a compressed file
    pub fn open(file: File) -> io::Result<Option<Reader>> {
        let Some(size) = logical_size(&file)? else { return Ok(None) };
        let stored = file.metadata()?.len();
        let chunks = size.div_ceil(CHUNK as u64);
        let table_len = chunks
            .checked_add(1)
            .and_then(|frames| frames.checked_mul(8))
            .and_then(|len| len.checked_add(8 + FOOTER_LEN as u64))
            .filter(|len| *len <= stored - HEADER_LEN as u64)
            .ok_or_else(|| damaged("no room for the seek table"))?;
        let mut tail = vec![0; table_len as usize];
        file.read_exact_at(&mut tail, stored - table_len)?;

        let word = |at: usize| u32::from_le_bytes(tail[at..at + 4].try_into().unwrap());
        let footer = tail.len() - FOOTER_LEN;
        if word(0) != TABLE_MAGIC
            || u64::from(word(4)) != table_len - 8
            || u64::from(word(footer)) != chunks + 1
            || tail[footer + 4] != 0
            || word(footer + 5) != SEEKABLE_MAGIC
        {
            return Err(damaged("bad seek table"));
        }
        let mut offsets = Vec::with_capacity(chunks as usize + 1);
        let mut end = 0u64;
        let mut unpacked = 0u64;
        for frame in tail[8..footer].as_chunks::<8>().0 {
            end += u64::from(u32::from_le_bytes(frame[..4].try_into().unwrap()));
            unpacked += u64::from(u32::from_le_bytes(frame[4..].try_into().unwrap()));
            offsets.push(end);
        }
        if offsets[0] != HEADER_LEN as u64 || end != stored - table_len || unpacked != size {
            return Err(damaged("seek table does not match the file"));
        }
        Ok(Some(Reader {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            file,
            size,
            offsets,
            next: AtomicUsize::new(0),
            prepared: AtomicUsize::new(0),
        }))
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    fn chunk_len(&self, index: usize) -> usize {
        (self.size - index as u64 * CHUNK as u64).min(CHUNK as u64) as usize
    }

    fn unpack_chunk(&self, index: usize) -> io::Result<Vec<u8>> {
        thread_local! {
            static ZSTD: RefCell<Option<Decompressor<'static>>> = const { RefCell::new(None) };
        }
        let (start, end) = (self.offsets[index], self.offsets[index + 1]);
        if end - start > compress_bound(CHUNK) as u64 {
            return Err(damaged("impossible piece"));
        }
        let mut stored = vec![0; (end - start) as usize];
        self.file.read_exact_at(&mut stored, start)?;
        let want = self.chunk_len(index);
        let mut plain = Vec::with_capacity(want);
        ZSTD.with_borrow_mut(|zstd| {
            if zstd.is_none() {
                *zstd = Some(Decompressor::new()?);
            }
            zstd.as_mut().unwrap().decompress_to_buffer(&stored, &mut plain)
        })
        .map_err(|e| damaged(&e.to_string()))?;
        if plain.len() != want {
            return Err(damaged("piece has the wrong size"));
        }
        Ok(plain)
    }

    /// The place for a piece in the cache. With `add` it is made if there is none.
    fn slot(&self, index: usize, add: bool) -> Option<Slot> {
        let mut cache = CACHE.lock().unwrap();
        let known = cache.iter().position(|(id, i, _)| (*id, *i) == (self.id, index));
        let entry = match known.and_then(|at| cache.remove(at)) {
            Some(entry) => entry,
            None if add => (self.id, index, Slot::default()),
            None => return None,
        };
        let slot = entry.2.clone();
        cache.truncate(CACHED_CHUNKS - 1);
        cache.push_front(entry);
        Some(slot)
    }

    fn cached_chunk(&self, index: usize) -> io::Result<Arc<Vec<u8>>> {
        let slot = self.slot(index, true).unwrap_or_default();
        let mut slot = slot.lock().unwrap();
        if let Some(chunk) = &*slot {
            return Ok(chunk.clone());
        }
        let chunk = Arc::new(self.unpack_chunk(index)?);
        *slot = Some(chunk.clone());
        Ok(chunk)
    }

    /// A piece that is there already
    fn ready_chunk(&self, index: usize) -> Option<Arc<Vec<u8>>> {
        self.slot(index, false)?.try_lock().ok()?.clone()
    }

    /// Fills the buffer unless the file ends first.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.read_with(buf, offset, |index| self.cached_chunk(index))
    }

    /// Fails with `WouldBlock` if something must be unpacked first.
    pub fn read_ready(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.read_with(buf, offset, |index| self.ready_chunk(index).ok_or(io::ErrorKind::WouldBlock.into()))
    }

    fn read_with(
        &self,
        buf: &mut [u8],
        offset: u64,
        chunk: impl Fn(usize) -> io::Result<Arc<Vec<u8>>>,
    ) -> io::Result<usize> {
        let mut done = 0;
        while done < buf.len() && offset + (done as u64) < self.size {
            let at = offset + done as u64;
            let chunk = chunk((at / CHUNK as u64) as usize)?;
            let from = &chunk[(at % CHUNK as u64) as usize..];
            let n = from.len().min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&from[..n]);
            done += n;
        }
        Ok(done)
    }

    /// The pieces that a program needs soon if it goes on like this. Give each to `prepare`.
    pub fn ahead(&self, offset: u64, len: usize) -> Range<usize> {
        if len == 0 || offset >= self.size {
            return 0..0;
        }
        let first = (offset / CHUNK as u64) as usize;
        let end = ((offset + len as u64).min(self.size).div_ceil(CHUNK as u64)) as usize;
        let expected = self.next.swap(end, Ordering::Relaxed);
        // Many programs only look at the beginning of a file
        let in_order = if first == 0 { end > 1 } else { first == expected || first + 1 == expected };
        if !in_order || first == 0 {
            self.prepared.store(0, Ordering::Relaxed);
        }
        if !in_order {
            return 0..0;
        }
        let until = (end + AHEAD).min(self.chunks());
        let from = self.prepared.fetch_max(until, Ordering::Relaxed).max(end);
        from..until.max(from)
    }

    /// Unpacks a piece, for later.
    pub fn prepare(&self, index: usize) {
        // An error is reported to whoever reads it
        let _ = self.cached_chunk(index);
    }

    fn chunks(&self) -> usize {
        self.offsets.len() - 1
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        CACHE.lock().unwrap().retain(|(id, ..)| *id != self.id);
    }
}

/// Writes the original content to the empty file `dst`. Pieces of zeros become holes.
pub fn unpack(reader: &Reader, dst: &File, crew: &Crew) -> io::Result<()> {
    crew.each(reader.chunks(), SHARE_UNPACK, &mut || true, &|index| {
        let plain = reader.unpack_chunk(index)?;
        if plain.iter().any(|b| *b != 0) {
            dst.write_all_at(&plain, index as u64 * CHUNK as u64)?;
        }
        Ok(true)
    })?;
    dst.set_len(reader.size)
}

/// Whether the compressed file unpacks to exactly `src`
pub fn same_content(
    src: &File,
    reader: &Reader,
    crew: &Crew,
    go_on: &mut (dyn FnMut() -> bool + Send),
) -> io::Result<bool> {
    let same = crew.each(reader.chunks(), SHARE_UNPACK, go_on, &|index| {
        let mut plain = vec![0; reader.chunk_len(index)];
        let n = read_up_to(src, &mut plain, index as u64 * CHUNK as u64)?;
        Ok(reader.unpack_chunk(index)? == plain[..n])
    })?;
    Ok(same && src.metadata()?.len() == reader.size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
    // The cache is shared, tests that depend on what is in it must not disturb each other
    static CACHE_TEST: Mutex<()> = Mutex::new(());

    fn crew() -> Crew {
        Crew::new(3)
    }

    #[test]
    fn ready_only_if_unpacked_before() {
        let _alone = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let content = text(4 * CHUNK);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        let mut buf = vec![0; 1000];
        let at = CHUNK as u64 + 500;
        assert_eq!(reader.read_ready(&mut buf, at).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        reader.prepare(1);
        assert_eq!(reader.read_ready(&mut buf, at).unwrap(), 1000);
        assert!(buf[..] == content[at as usize..][..1000]);
        let across = 2 * CHUNK as u64 - 500;
        assert_eq!(reader.read_ready(&mut buf, across).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(reader.read_ready(&mut buf, 4 * CHUNK as u64).unwrap(), 0, "the end needs nothing");
    }

    #[test]
    fn prepares_ahead_only_in_order() {
        let reader = Reader::open(packed(&text(20 * CHUNK))).unwrap().unwrap();
        let ahead = |piece: usize, pieces: usize| reader.ahead((piece * CHUNK) as u64, pieces * CHUNK);
        assert_eq!(reader.ahead(0, 1000), 0..0, "only looks at the beginning");
        assert_eq!(ahead(1, 1), 2..10);
        assert_eq!(ahead(2, 1), 10..11, "each piece once");
        assert_eq!(ahead(3, 2), 11..13);
        assert_eq!(reader.ahead(5 * CHUNK as u64, 100), 13..14);
        assert!(reader.ahead(5 * CHUNK as u64 + 100, 100).is_empty(), "small steps in the same piece");
        assert!(ahead(15, 1).is_empty(), "a jump");
        assert_eq!(ahead(16, 1), 17..20, "not after the end");
        assert!(ahead(20, 1).is_empty());
        assert_eq!(ahead(0, 1).len(), 0);
        assert_eq!(ahead(0, 2), 2..10, "again from the start");
    }

    #[test]
    fn many_threads_read_the_same() {
        let _alone = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let content = text(30 * CHUNK + 5);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        std::thread::scope(|scope| {
            for thread in 0..6 {
                let (reader, content) = (&reader, &content);
                scope.spawn(move || {
                    let mut buf = vec![0; 200_000];
                    for i in 0..60 {
                        let at = (i * 77_777 + thread * 31) % content.len();
                        let n = reader.read_at(&mut buf, at as u64).unwrap();
                        assert!(buf[..n] == content[at..(at + buf.len()).min(content.len())]);
                        reader.prepare((i + thread) % 31);
                    }
                });
            }
        });
    }

    use std::io::{Seek, Write};
    use std::os::unix::fs::MetadataExt;
    use std::process::{Command, Stdio};

    fn text(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 32);
        let mut i = 0u64;
        while out.len() < len {
            writeln!(out, "line {i} of {}", i * 7919 % 1000).unwrap();
            i += 1;
        }
        out.truncate(len);
        out
    }

    fn file(content: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(content).unwrap();
        f
    }

    fn packed(content: &[u8]) -> File {
        let dst = tempfile::tempfile().unwrap();
        let got = pack(&file(content), &dst, 3, u64::MAX, &crew(), &mut || true).unwrap();
        assert_eq!(got, Packed::Done(dst.metadata().unwrap().len()));
        dst
    }

    fn contents(f: &File) -> Vec<u8> {
        let mut out = vec![0; f.metadata().unwrap().len() as usize];
        f.read_exact_at(&mut out, 0).unwrap();
        out
    }

    #[test]
    fn round_trip() {
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 77] {
            let content = text(len);
            let packed = packed(&content);
            assert_eq!(logical_size(&packed).unwrap(), Some(len as u64));
            let reader = Reader::open(packed).unwrap().unwrap();
            assert_eq!(reader.size(), len as u64);
            let plain = tempfile::tempfile().unwrap();
            unpack(&reader, &plain, &crew()).unwrap();
            assert!(contents(&plain) == content, "length {len}");
            assert!(same_content(&file(&content), &reader, &crew(), &mut || true).unwrap());
        }
    }

    #[test]
    fn a_changed_byte_is_not_the_same_content() {
        let mut content = text(2 * CHUNK);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        content[CHUNK + 5] ^= 1;
        assert!(!same_content(&file(&content), &reader, &crew(), &mut || true).unwrap());
    }

    #[test]
    fn random_reads_match() {
        let content = text(3 * CHUNK + 77);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        for (off, len) in [
            (0, 10),
            (CHUNK - 5, 10),
            (CHUNK, CHUNK),
            (100, 3 * CHUNK),
            (3 * CHUNK + 70, 100),
            (3 * CHUNK + 77, 5),
            (9 * CHUNK, 5),
        ] {
            let mut buf = vec![0; len];
            let n = reader.read_at(&mut buf, off as u64).unwrap();
            let want = &content[off.min(content.len())..(off + len).min(content.len())];
            assert!(&buf[..n] == want, "offset {off} length {len}");
        }
    }

    #[test]
    fn plain_zstd_unpacks_it() {
        let content = text(2 * CHUNK + 9);
        let mut packed = packed(&content);
        packed.rewind().unwrap();
        let out = Command::new("zstd").arg("-dc").stdin(Stdio::from(packed)).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout == content);
    }

    /// A file in memory that refuses some changes
    fn sealed(content: &[u8], seals: SealFlags) -> File {
        let file: File = memfd_create("test", MemfdFlags::ALLOW_SEALING).unwrap().into();
        file.write_all_at(content, 0).unwrap();
        fcntl_add_seals(&file, seals).unwrap();
        file
    }

    #[test]
    fn overwrites() {
        let sizes = [0, 10, 32, 33, 5000, CHUNK, 3 * CHUNK + 7];
        for (from, to) in sizes.iter().flat_map(|from| sizes.map(|to| (*from, to))) {
            let (from, to) = (file(&text(from)), file(&vec![1; to]));
            overwrite(&from, &to).unwrap();
            assert!(contents(&to) == contents(&from));
        }
    }

    #[test]
    fn file_stays_as_it_was_if_there_is_no_room() {
        let old = text(2 * CHUNK + 100);
        let to = sealed(&old, SealFlags::GROW);
        let failed = overwrite(&file(&vec![1; 5 * CHUNK]), &to).unwrap_err();
        assert!(!failed.damaged);
        assert!(contents(&to) == old);
        // And it is said if it does not
        assert!(overwrite(&file(b"short"), &sealed(&old, SealFlags::SHRINK)).unwrap_err().damaged);
    }

    #[test]
    fn half_overwritten_file_is_not_taken_for_a_whole_one() {
        let content = text(20 * CHUNK);
        let to = file(&contents(&packed(&content)));
        let stored = to.metadata().unwrap().len();
        // The same steps up to where the header would be written
        to.write_all_at(&content[stored as usize..], stored).unwrap();
        assert!(Reader::open(to.try_clone().unwrap()).is_err());
        to.write_all_at(&content[HEADER_LEN..stored as usize], HEADER_LEN as u64).unwrap();
        assert!(Reader::open(to.try_clone().unwrap()).is_err());
        to.write_all_at(&content[..HEADER_LEN], 0).unwrap();
        assert!(Reader::open(to).unwrap().is_none());
    }

    #[test]
    fn other_files_are_not_ours() {
        for content in [&b""[..], b"short", &text(1000), &zstd::bulk::compress(&text(1000), 3).unwrap()] {
            assert_eq!(logical_size(&file(content)).unwrap(), None);
            assert!(Reader::open(file(content)).unwrap().is_none());
        }
    }

    #[test]
    fn stops_at_limit() {
        let dst = tempfile::tempfile().unwrap();
        let got = pack(&file(&text(4 * CHUNK)), &dst, 3, 1000, &crew(), &mut || true).unwrap();
        assert_eq!(got, Packed::TooBig);
    }

    #[test]
    fn can_be_stopped() {
        let dst = tempfile::tempfile().unwrap();
        let mut left = 2;
        let got = pack(&file(&text(4 * CHUNK)), &dst, 3, u64::MAX, &crew(), &mut || {
            left -= 1;
            left >= 0
        })
        .unwrap();
        assert_eq!(got, Packed::Stopped);
    }

    #[test]
    fn damage_is_reported() {
        let content = text(2 * CHUNK + 9);
        let good = contents(&packed(&content));
        let read_all = |bytes: &[u8]| -> io::Result<Vec<u8>> {
            let Some(reader) = Reader::open(file(bytes))? else { return Err(io::Error::other("not ours")) };
            let mut out = vec![0; content.len()];
            let mut done = 0;
            while done < out.len() {
                match reader.read_at(&mut out[done..], done as u64)? {
                    0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                    n => done += n,
                }
            }
            Ok(out)
        };
        assert!(read_all(&good).unwrap() == content);
        // Size in the header, first frame, last frame, seek table, footer.
        for at in [24, 31, HEADER_LEN + 40, good.len() - 60, good.len() - 20, good.len() - 9, good.len() - 1] {
            let mut bad = good.clone();
            bad[at] ^= 0x15;
            if let Ok(got) = read_all(&bad) {
                panic!("damage at {at} of {} went unnoticed, content equal: {}", good.len(), got == content);
            }
        }
        for len in [HEADER_LEN, HEADER_LEN + 100, good.len() - 1] {
            assert!(read_all(&good[..len]).is_err(), "cut to {len}");
        }
    }

    #[test]
    fn zeros_become_holes() {
        let mut content = text(20 * CHUNK);
        content[CHUNK..19 * CHUNK].fill(0);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        let plain = tempfile::tempfile().unwrap();
        unpack(&reader, &plain, &crew()).unwrap();
        assert!(contents(&plain) == content);
        assert!(plain.metadata().unwrap().blocks() * 512 <= 4 * CHUNK as u64);
    }

    #[test]
    fn trailing_zeros_keep_the_size() {
        let mut content = text(3 * CHUNK);
        content[CHUNK..].fill(0);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        let plain = tempfile::tempfile().unwrap();
        unpack(&reader, &plain, &crew()).unwrap();
        assert!(contents(&plain) == content);
    }
}
