use std::ops::Range;

use bitvec::bitbox;
use bitvec::boxed::BitBox;
use blake3::guts::{hash_subtree, parent_cv, CHUNK_LEN};
use blake3::Hash;

#[derive(Clone)]
pub struct MemoHash {
    /// How many chunks do we memoize?
    memo_log2: u32,
    /// The memoized hashes
    hashes: Box<[Hash]>,
    /// Which hashes are valid?
    valid: BitBox,
}

impl MemoHash {
    pub fn new(memo_log2: u32, len: usize) -> MemoHash {
        let chunks = len.div_ceil(CHUNK_LEN);
        let hashes = chunks.div_ceil(1 << memo_log2);
        MemoHash {
            memo_log2,
            hashes: vec![Hash::from_bytes([0u8; 32]); hashes].into_boxed_slice(),
            valid: bitbox![0; hashes],
        }
    }

    /// How many chunks are part of each memoized hash?
    fn chunk_count(&self) -> usize {
        1 << self.memo_log2
    }

    fn hash_subtree(&self, data: &[u8], chunk_idx: usize) -> Hash {
        let chunk_count = self.chunk_count();
        let start = chunk_idx * CHUNK_LEN;
        let end = std::cmp::min(start + chunk_count * CHUNK_LEN, data.len());
        let is_root = chunk_idx == 0 && data.len() < chunk_count * CHUNK_LEN;
        hash_subtree(chunk_idx as u64, &data[start..end], is_root)
    }

    pub fn memoize_subtrees(&mut self, data: &[u8]) {
        let chunk_count = self.chunk_count();
        for idx in self.valid.iter_zeros() {
            let chunk_idx = idx * chunk_count;
            self.hashes[idx] = self.hash_subtree(data, chunk_idx);
        }
        self.valid.fill(true);
    }

    pub fn invalidate_range(&mut self, range: Range<usize>) {
        let chunk_count = self.chunk_count();
        let start = range.start / chunk_count / CHUNK_LEN;
        let end = 1 + (range.end - 1) / chunk_count / CHUNK_LEN;
        self.valid[start..end].fill(false);
    }

    pub fn hash(&self, data: &[u8]) -> Hash {
        let mut stack: Vec<Hash> = Vec::new();
        let last_idx = self.hashes.len() - 1;
        for (idx, (memo_hash, valid)) in self.hashes.iter().zip(self.valid.iter()).enumerate() {
            let mut new_cv = if *valid {
                *memo_hash
            } else {
                self.hash_subtree(data, idx * self.chunk_count())
            };
            let mut total_chunks = idx + 1;
            while total_chunks & 1 == 0 {
                let is_root = stack.len() == 1 && idx == last_idx;
                new_cv = parent_cv(&stack.pop().unwrap(), &new_cv, is_root);
                total_chunks >>= 1;
            }
            stack.push(new_cv);
        }
        while stack.len() > 1 {
            let right = stack.pop().unwrap();
            let left = stack.pop().unwrap();
            let is_root = stack.len() == 0;
            stack.push(parent_cv(&left, &right, is_root));
        }
        stack.pop().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_with_len(buflen: usize, memo_log2: u32) {
        let buf = vec![42u8; buflen];
        let mut memo = MemoHash::new(memo_log2, buf.len());
        memo.memoize_subtrees(&buf);
        assert_eq!(memo.hash(&buf), blake3::hash(&buf));
    }

    #[test]
    fn test_single_chunk() {
        test_with_len(100, 0);
    }

    #[test]
    fn test_second_layer() {
        test_with_len(1 << 14, 1);
    }

    #[test]
    fn test_unaligned() {
        test_with_len(100 + (1 << 14), 1);
    }

    #[test]
    fn test_memo_hash() {
        const BUF_LEN: usize = 1 << 20;
        let mut buf: Vec<u8> = Vec::with_capacity(BUF_LEN);
        for idx in 0..BUF_LEN {
            buf.push(idx as u8);
        }

        let mut memo = MemoHash::new(2, buf.len());
        // Initial hash
        memo.memoize_subtrees(&buf);
        assert!(memo.valid.first_zero().is_none());
        assert_eq!(memo.hash(&buf), blake3::hash(&buf));

        // Modify the buffer
        let idx = (1 << 12) + 1000;
        buf[idx] += 1;
        memo.invalidate_range(idx..(idx + 1));
        assert!(memo.valid.first_zero().is_some());
        // Hash should be correct with on-the-fly recalculation of the changed range.
        assert_eq!(memo.hash(&buf), blake3::hash(&buf));
        memo.memoize_subtrees(&buf);
        assert_eq!(memo.hash(&buf), blake3::hash(&buf));
    }
}
