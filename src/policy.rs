//! Decides whether a file is worth compressing.

use std::fs::File;
use std::io;

use zstd::bulk::Compressor;
use zstd::zstd_safe::compress_bound;

use crate::format::read_up_to;

/// Files of this size and smaller are left alone
pub const SMALL: u64 = BLOCK;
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

/// A quick guess from a few samples across the file
pub fn looks_compressible(file: &File, size: u64, min_saving: f64) -> io::Result<bool> {
    let mut zstd = Compressor::new(1)?;
    let mut sample = vec![0; SAMPLE_LEN];
    let mut out: Vec<u8> = Vec::with_capacity(compress_bound(SAMPLE_LEN));
    let last = size.saturating_sub(SAMPLE_LEN as u64);
    // Small files are read completely, larger ones from the start to the end in even steps
    let step = (last / (SAMPLES - 1)).max(SAMPLE_LEN as u64);
    let (mut before, mut after) = (0, 0);
    for i in 0..SAMPLES {
        let n = read_up_to(file, &mut sample, i * step)?;
        if n == 0 {
            break;
        }
        out.clear();
        zstd.compress_to_buffer(&sample[..n], &mut out)?;
        before += n;
        after += out.len();
    }
    Ok((after as f64) <= before as f64 * (1.0 - min_saving))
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

    fn looks(content: &[u8]) -> bool {
        looks_compressible(&file(content), content.len() as u64, 0.1).unwrap()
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
    fn half_random_file_is_sampled_everywhere() {
        let mut content = random(2_000_000);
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
