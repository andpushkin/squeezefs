//! The format of a compressed file: a zstd stream in the zstd seekable format.
//!
//! | header, 32 bytes | one zstd frame per 128 KiB piece | seek table |
//!
//! Header and seek table are skippable frames, so `zstd -d` unpacks the file.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use zstd::bulk::{Compressor, Decompressor};
use zstd::zstd_safe::{CParameter, compress_bound};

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

/// Writes a compressed copy of `src` to the empty file `dst`.
///
/// `go_on` is asked before every piece and may wait.
pub fn pack(
    src: &File,
    dst: &File,
    level: i32,
    limit: u64,
    go_on: &mut dyn FnMut() -> bool,
) -> io::Result<Packed> {
    let size = src.metadata()?.len();
    let mut zstd = Compressor::new(level)?;
    zstd.set_parameter(CParameter::ChecksumFlag(true))?;
    let mut plain = vec![0; CHUNK];
    let mut out: Vec<u8> = Vec::with_capacity(compress_bound(CHUNK));

    dst.write_all_at(&header(size), 0)?;
    let mut end = HEADER_LEN as u64;
    let mut table = Vec::new();
    let mut add_frame = |stored: usize, unpacked: usize| {
        table.extend_from_slice(&(stored as u32).to_le_bytes());
        table.extend_from_slice(&(unpacked as u32).to_le_bytes());
        table.len()
    };
    let mut table_len = add_frame(HEADER_LEN, 0);

    let mut read = 0;
    while read < size {
        if !go_on() {
            return Ok(Packed::Stopped);
        }
        let n = read_up_to(src, &mut plain, read)?;
        if n as u64 != (size - read).min(CHUNK as u64) {
            // The file became shorter
            return Ok(Packed::Stopped);
        }
        out.clear();
        zstd.compress_to_buffer(&plain[..n], &mut out)?;
        if end + (out.len() + table_len + 8 + FOOTER_LEN) as u64 > limit {
            return Ok(Packed::TooBig);
        }
        dst.write_all_at(&out, end)?;
        end += out.len() as u64;
        read += n as u64;
        table_len = add_frame(out.len(), n);
    }

    let mut tail = Vec::with_capacity(table.len() + 8 + FOOTER_LEN);
    tail.extend_from_slice(&TABLE_MAGIC.to_le_bytes());
    tail.extend_from_slice(&((table.len() + FOOTER_LEN) as u32).to_le_bytes());
    let frames = (table.len() / 8) as u32;
    tail.append(&mut table);
    tail.extend_from_slice(&frames.to_le_bytes());
    tail.push(0);
    tail.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());
    dst.write_all_at(&tail, end)?;
    Ok(Packed::Done(end + tail.len() as u64))
}

/// Random access to a compressed file
pub struct Reader {
    id: u64,
    file: File,
    size: u64,
    /// Where each piece begins in the file, and the end of the last one
    offsets: Vec<u64>,
}

type CachedChunk = (u64, usize, Arc<Vec<u8>>);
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
        for frame in tail[8..footer].chunks_exact(8) {
            end += u64::from(u32::from_le_bytes(frame[..4].try_into().unwrap()));
            unpacked += u64::from(u32::from_le_bytes(frame[4..].try_into().unwrap()));
            offsets.push(end);
        }
        if offsets[0] != HEADER_LEN as u64 || end != stored - table_len || unpacked != size {
            return Err(damaged("seek table does not match the file"));
        }
        Ok(Some(Reader { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), file, size, offsets }))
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

    fn cached_chunk(&self, index: usize) -> io::Result<Arc<Vec<u8>>> {
        {
            let mut cache = CACHE.lock().unwrap();
            if let Some(at) = cache.iter().position(|(id, i, _)| (*id, *i) == (self.id, index)) {
                let hit = cache.remove(at).unwrap();
                let data = hit.2.clone();
                cache.push_front(hit);
                return Ok(data);
            }
        }
        let data = Arc::new(self.unpack_chunk(index)?);
        let mut cache = CACHE.lock().unwrap();
        cache.truncate(CACHED_CHUNKS - 1);
        cache.push_front((self.id, index, data.clone()));
        Ok(data)
    }

    /// Fills the buffer unless the file ends first.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut done = 0;
        while done < buf.len() && offset + (done as u64) < self.size {
            let at = offset + done as u64;
            let chunk = self.cached_chunk((at / CHUNK as u64) as usize)?;
            let from = &chunk[(at % CHUNK as u64) as usize..];
            let n = from.len().min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&from[..n]);
            done += n;
        }
        Ok(done)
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
pub fn unpack(reader: &Reader, dst: &File) -> io::Result<()> {
    for index in 0..reader.chunks() {
        let plain = reader.unpack_chunk(index)?;
        if plain.iter().any(|b| *b != 0) {
            dst.write_all_at(&plain, index as u64 * CHUNK as u64)?;
        }
    }
    dst.set_len(reader.size)
}

/// Whether the compressed file unpacks to exactly `src`
pub fn same_content(src: &File, reader: &Reader, go_on: &mut dyn FnMut() -> bool) -> io::Result<bool> {
    let mut plain = vec![0; CHUNK];
    for index in 0..reader.chunks() {
        if !go_on() {
            return Ok(false);
        }
        let n = read_up_to(src, &mut plain, index as u64 * CHUNK as u64)?;
        if reader.unpack_chunk(index)? != plain[..n] {
            return Ok(false);
        }
    }
    Ok(src.metadata()?.len() == reader.size)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let got = pack(&file(content), &dst, 3, u64::MAX, &mut || true).unwrap();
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
            unpack(&reader, &plain).unwrap();
            assert!(contents(&plain) == content, "length {len}");
            assert!(same_content(&file(&content), &reader, &mut || true).unwrap());
        }
    }

    #[test]
    fn a_changed_byte_is_not_the_same_content() {
        let mut content = text(2 * CHUNK);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        content[CHUNK + 5] ^= 1;
        assert!(!same_content(&file(&content), &reader, &mut || true).unwrap());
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
        let got = pack(&file(&text(4 * CHUNK)), &dst, 3, 1000, &mut || true).unwrap();
        assert_eq!(got, Packed::TooBig);
    }

    #[test]
    fn can_be_stopped() {
        let dst = tempfile::tempfile().unwrap();
        let mut left = 2;
        let got = pack(&file(&text(4 * CHUNK)), &dst, 3, u64::MAX, &mut || {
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
        unpack(&reader, &plain).unwrap();
        assert!(contents(&plain) == content);
        assert!(plain.metadata().unwrap().blocks() * 512 <= 4 * CHUNK as u64);
    }

    #[test]
    fn trailing_zeros_keep_the_size() {
        let mut content = text(3 * CHUNK);
        content[CHUNK..].fill(0);
        let reader = Reader::open(packed(&content)).unwrap().unwrap();
        let plain = tempfile::tempfile().unwrap();
        unpack(&reader, &plain).unwrap();
        assert!(contents(&plain) == content);
    }
}
