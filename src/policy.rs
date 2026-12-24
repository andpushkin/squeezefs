//! Decides whether a file is worth compressing.

use std::fs::File;
use std::io;

use zstd::bulk::Compressor;
use zstd::zstd_safe::compress_bound;

use crate::format::read_up_to;

/// Files of this size and smaller are left alone. At most one block could be saved, which is not
/// worth the work: they are a quarter to a third of all files that could become smaller, but only 0.5 %
/// (programs) to 5 % (source code) of what can be saved.
pub const SMALL: u64 = 2 * BLOCK;
/// What filesystems usually allocate in
const BLOCK: u64 = 4096;

const SAMPLES: u64 = 4;
const SAMPLE_LEN: usize = 64 * 1024;

/// The largest compressed size that still saves enough, in whole blocks
pub fn limit(size: u64, allocated: u64, min_saving: f64) -> u64 {
    let mut takes = size.next_multiple_of(BLOCK);
    if allocated > 0 {
        takes = takes.min(allocated);
    }
    (takes as f64 * (1.0 - min_saving)) as u64 / BLOCK * BLOCK
}

/// A few pieces from across a file, to judge it without reading all of it
pub struct Samples {
    size: u64,
    /// One after the other. Only the last one can be shorter than the others.
    bytes: Vec<u8>,
}

impl Samples {
    pub fn read(file: &File, size: u64) -> io::Result<Samples> {
        let mut bytes = vec![0; SAMPLES as usize * SAMPLE_LEN];
        let last = size.saturating_sub(SAMPLE_LEN as u64);
        // Small files are read completely, larger ones from the start to the end in even steps
        let step = (last / (SAMPLES - 1)).max(SAMPLE_LEN as u64);
        let mut len = 0;
        for i in 0..SAMPLES {
            let n = read_up_to(file, &mut bytes[len..][..SAMPLE_LEN], i * step)?;
            len += n;
            if n < SAMPLE_LEN {
                break;
            }
        }
        bytes.truncate(len);
        Ok(Samples { size, bytes })
    }

    /// Files with the same hash get the same answer. This is FNV-1a, because it is saved and must
    /// stay the same.
    pub fn hash(&self) -> u64 {
        let size = self.size.to_le_bytes();
        size.iter().chain(&self.bytes).fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// A quick guess
    pub fn look_compressible(&self, min_saving: f64) -> io::Result<bool> {
        let mut zstd = Compressor::new(1)?;
        let mut out: Vec<u8> = Vec::with_capacity(compress_bound(SAMPLE_LEN));
        let mut after = 0;
        for sample in self.bytes.chunks(SAMPLE_LEN) {
            out.clear();
            zstd.compress_to_buffer(sample, &mut out)?;
            after += out.len();
        }
        Ok((after as f64) <= self.bytes.len() as f64 * (1.0 - min_saving))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn file(content: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(content).unwrap();
        f
    }

    fn random(len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        File::open("/dev/urandom").unwrap().read_exact(&mut out).unwrap();
        out
    }

    fn samples(content: &[u8]) -> Samples {
        Samples::read(&file(content), content.len() as u64).unwrap()
    }

    fn looks(content: &[u8]) -> bool {
        samples(content).look_compressible(0.3).unwrap()
    }

    #[test]
    fn text_is_worth_it() {
        assert!(looks(&b"some words again and again ".repeat(300)));
        assert!(looks(&b"some words again and again ".repeat(100_000)));
    }

    #[test]
    fn random_is_not() {
        assert!(!looks(&random(9000)));
        assert!(!looks(&random(3_000_000)));
    }

    #[test]
    fn a_little_is_not_enough() {
        // A quarter of it can be compressed to nearly nothing
        let mut content = random(75_000);
        content.extend(vec![0; 25_000]);
        assert!(!looks(&content));
        assert!(samples(&content).look_compressible(0.1).unwrap());
    }

    #[test]
    fn hash_stays_the_same() {
        // Calculated by another program: 8 bytes with the size, then the content
        assert_eq!(samples(b"").hash(), 0xa8c7_f832_281a_39c5);
        assert_eq!(samples(b"foobar").hash(), 0xb277_229a_2d9d_19f2);
        let content = random(1_000_000);
        assert_eq!(samples(&content).hash(), samples(&content).hash());
        assert_ne!(samples(&content).hash(), samples(&content[..999_999]).hash());
        let mut other = content.clone();
        other[999_999] ^= 1;
        assert_ne!(samples(&content).hash(), samples(&other).hash());
    }

    #[test]
    fn half_random_file_is_sampled_everywhere() {
        let mut content = random(1_500_000);
        content.extend(b"some words again and again ".repeat(80_000));
        assert!(looks(&content));
    }

    #[test]
    fn limit_counts_blocks() {
        // Two blocks can only become one
        assert_eq!(limit(5000, 8192, 0.1), 4096);
        // 25 blocks, 10 % less is 22.5
        assert_eq!(limit(100_000, 102_400, 0.1), 22 * 4096);
        // One block cannot become less
        assert_eq!(limit(4096, 4096, 0.1), 0);
    }

    #[test]
    fn limit_of_a_sparse_file_counts_what_it_takes() {
        assert_eq!(limit(1 << 30, 40_960, 0.1), 9 * 4096);
    }

    #[test]
    fn limit_without_block_count() {
        // Some filesystems report 0 blocks
        assert_eq!(limit(40_960, 0, 0.1), 9 * 4096);
    }
}
