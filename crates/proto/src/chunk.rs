//! Content-defined chunking for large files (exec mode).
//!
//! Files of at least [`CHUNK_THRESHOLD`] bytes are split into blocks whose
//! boundaries depend on the content (a gear rolling hash), not on offsets.
//! A helper fetches only the blocks a job actually reads and stores them in
//! its content store by hash, so:
//!
//! - reading 1 KiB of a 200 MiB file costs one block, not the whole file;
//! - after a file changes, blocks whose bytes did not change keep their
//!   hash, even when an insertion shifted them, and are not transferred again.
//!
//! Only `corefarmd` computes block lists; helpers just follow them. The
//! parameters are part of the wire contract only in the sense that changing
//! them makes old cached blocks useless, not incorrect.

use serde::{Deserialize, Serialize};

use crate::Digest;

/// Smaller files travel whole: one round trip, and the cut-off keeps block
/// lists out of the way for the many headers and small libraries.
pub const CHUNK_THRESHOLD: u64 = 2 << 20;
/// No block is shorter than this, except a file's last one.
pub const MIN_BLOCK: u64 = 256 << 10;
/// No block is longer than this.
pub const MAX_BLOCK: u64 = 4 << 20;
/// A boundary is where the top bits of the rolling hash are zero: 20 bits
/// give an average of about 1 MiB past [`MIN_BLOCK`]. The top bits depend
/// on the last 64 bytes, which makes the hash a 64-byte rolling window.
const BOUNDARY_MASK: u64 = ((1 << 20) - 1) << 44;

/// One block of a file: its length and BLAKE3 hash. Blocks are listed in
/// file order; a block's offset is the sum of the lengths before it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRef {
    pub len: u32,
    pub hash: Digest,
}

/// A block to read: where it is in the file and what it must hash to.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRange {
    pub offset: u64,
    pub len: u32,
    pub hash: Digest,
}

/// Gear table: 256 pseudo-random words from splitmix64 with a fixed seed, so
/// every machine computes the same boundaries.
const GEAR: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut x: u64 = 0x636f_7265_6661_726d; // "corefarm"
    let mut i = 0;
    while i < 256 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
};

/// Streaming chunker: feed a file's bytes in any slicing, get the whole-file
/// hash and the block list. The whole-file hash equals [`crate::digest`] of
/// the content.
pub struct Chunker {
    gear: u64,
    /// Bytes in the current, unfinished block.
    len: u64,
    block: blake3::Hasher,
    whole: blake3::Hasher,
    blocks: Vec<BlockRef>,
}

impl Default for Chunker {
    fn default() -> Self {
        Self::new()
    }
}

impl Chunker {
    pub fn new() -> Self {
        Chunker { gear: 0, len: 0, block: blake3::Hasher::new(), whole: blake3::Hasher::new(), blocks: Vec::new() }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.whole.update(data);
        while !data.is_empty() {
            let (n, cut) = self.scan(data);
            self.block.update(&data[..n]);
            self.len += n as u64;
            data = &data[n..];
            if cut {
                self.cut();
            }
        }
    }

    /// How many bytes of `data` belong to the current block, and whether the
    /// block ends there.
    fn scan(&mut self, data: &[u8]) -> (usize, bool) {
        // Bytes before the last 64 of the minimum can't influence a boundary
        // decision, so they are skipped without hashing.
        let skip = (MIN_BLOCK - 64).saturating_sub(self.len).min(data.len() as u64) as usize;
        for (i, &b) in data.iter().enumerate().skip(skip) {
            self.gear = (self.gear << 1).wrapping_add(GEAR[b as usize]);
            let len = self.len + i as u64 + 1;
            if len >= MAX_BLOCK || (len >= MIN_BLOCK && self.gear & BOUNDARY_MASK == 0) {
                return (i + 1, true);
            }
        }
        (data.len(), false)
    }

    fn cut(&mut self) {
        let hash = *std::mem::replace(&mut self.block, blake3::Hasher::new()).finalize().as_bytes();
        self.blocks.push(BlockRef { len: self.len as u32, hash });
        self.len = 0;
        self.gear = 0;
    }

    /// Whole-file hash and blocks. An empty input has no blocks.
    pub fn finish(mut self) -> (Digest, Vec<BlockRef>) {
        if self.len > 0 {
            self.cut();
        }
        (*self.whole.finalize().as_bytes(), self.blocks)
    }
}

/// Start offset of every block, plus the total size at the end.
pub fn block_offsets(blocks: &[BlockRef]) -> Vec<u64> {
    let mut out = Vec::with_capacity(blocks.len() + 1);
    let mut off = 0u64;
    out.push(0);
    for b in blocks {
        off += u64::from(b.len);
        out.push(off);
    }
    out
}

/// Indexes of the blocks that hold bytes `[offset, offset + size)`, given
/// [`block_offsets`]. Empty past the end of the file.
pub fn covering(offsets: &[u64], offset: u64, size: u64) -> std::ops::Range<usize> {
    let total = *offsets.last().unwrap_or(&0);
    if size == 0 || offset >= total {
        return 0..0;
    }
    let end = (offset + size).min(total);
    // offsets[i] <= offset < offsets[i + 1]
    let first = offsets.partition_point(|&o| o <= offset) - 1;
    let last = offsets.partition_point(|&o| o < end) - 1;
    first..last + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest;

    /// Deterministic pseudo-random bytes (xorshift), incompressible enough.
    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn chunk(data: &[u8], step: usize) -> (Digest, Vec<BlockRef>) {
        let mut c = Chunker::new();
        for piece in data.chunks(step) {
            c.update(piece);
        }
        c.finish()
    }

    #[test]
    fn blocks_cover_the_file_within_bounds() {
        let data = noise(20 << 20, 1);
        let (whole, blocks) = chunk(&data, 1 << 20);
        assert_eq!(whole, digest(&data));
        let offsets = block_offsets(&blocks);
        assert_eq!(*offsets.last().unwrap(), data.len() as u64);
        for (i, b) in blocks.iter().enumerate() {
            let (s, e) = (offsets[i] as usize, offsets[i + 1] as usize);
            assert_eq!(b.hash, digest(&data[s..e]));
            assert!(u64::from(b.len) <= MAX_BLOCK);
            if i + 1 < blocks.len() {
                assert!(u64::from(b.len) >= MIN_BLOCK, "block {i} too short: {}", b.len);
            }
        }
        // Average near 1 MiB past the minimum: roughly 10-20 blocks for 20 MiB.
        assert!((8..=40).contains(&blocks.len()), "{} blocks", blocks.len());
    }

    #[test]
    fn boundaries_do_not_depend_on_feed_size() {
        let data = noise(9 << 20, 2);
        let a = chunk(&data, 4096);
        assert_eq!(a, chunk(&data, 1 << 20));
        assert_eq!(a, chunk(&data, 7_777_777));
    }

    #[test]
    fn edits_keep_most_blocks() {
        let data = noise(24 << 20, 3);
        let (_, before) = chunk(&data, 1 << 20);
        let mut edited = data.clone();
        // An insertion shifts everything after it; an overwrite does not.
        edited.splice(10 << 20..10 << 20, b"inserted bytes".iter().copied());
        edited[18 << 20] ^= 0xff;
        let (_, after) = chunk(&edited, 1 << 20);
        let old: std::collections::HashSet<_> = before.iter().map(|b| b.hash).collect();
        let changed = after.iter().filter(|b| !old.contains(&b.hash)).count();
        assert!(changed <= 4, "{changed} of {} blocks changed", after.len());
    }

    #[test]
    fn small_and_empty_inputs() {
        assert_eq!(chunk(b"", 10).1, Vec::new());
        let (whole, blocks) = chunk(b"hello", 2);
        assert_eq!(blocks, vec![BlockRef { len: 5, hash: digest(b"hello") }]);
        assert_eq!(whole, digest(b"hello"));
        // Uniform data never hits a boundary: blocks of the maximum size.
        let (_, blocks) = chunk(&vec![0u8; 9 << 20], 1 << 20);
        assert_eq!(blocks.iter().map(|b| u64::from(b.len)).collect::<Vec<_>>(), [MAX_BLOCK, MAX_BLOCK, 1 << 20]);
    }

    #[test]
    fn covering_ranges() {
        let b = |len| BlockRef { len, hash: [0; 32] };
        let offsets = block_offsets(&[b(10), b(20), b(30)]); // 0, 10, 30, 60
        assert_eq!(covering(&offsets, 0, 1), 0..1);
        assert_eq!(covering(&offsets, 9, 2), 0..2);
        assert_eq!(covering(&offsets, 10, 20), 1..2);
        assert_eq!(covering(&offsets, 29, 100), 1..3);
        assert_eq!(covering(&offsets, 59, 1), 2..3);
        assert_eq!(covering(&offsets, 60, 1), 0..0);
        assert_eq!(covering(&offsets, 5, 0), 0..0);
        assert_eq!(covering(&block_offsets(&[]), 0, 10), 0..0);
    }
}
