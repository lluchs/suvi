use std::cmp::{max, min};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use anyhow::Result;
use vinter_common::CrashPersistenceType;

use crate::config::{CacheMode, CrashImageGeneratorOptions};
use crate::set::{random_bitvec, random_subsets_limit};
use crate::{MemoryImage, MemoryImageMmap};
use vinter_common::trace::Metadata;

#[derive(Debug, Clone)]
pub struct MemoryWrite {
    pub address_start: usize,
    pub value: Vec<u8>,
    pub metadata: Metadata,
    /// Counter for sorting strongly-ordered cached writes.
    counter: u64,
}

impl MemoryWrite {
    pub fn line(&self) -> usize {
        self.address_start / CACHELINE_SIZE
    }

    pub fn address_end(&self) -> usize {
        self.address_start + self.value.len()
    }

    pub fn address_range(&self) -> Range<usize> {
        self.address_start..self.address_end()
    }

    /// Apply this write to the given image.
    pub fn apply_to(&self, image: &mut impl MemoryImage) {
        image[self.address_range()].copy_from_slice(&self.value);
    }
}

#[derive(Clone)]
pub struct DirtyCacheLine {
    /// Weakly ordered non-temporal stores.
    unordered_writes: Vec<MemoryWrite>,
    /// Strongly ordered writes to cache.
    ordered_writes: Vec<MemoryWrite>,
    /// everything up until but excluding this index in `ordered_writes` has been marked for flushing
    flushed_index: usize,
}

impl Default for DirtyCacheLine {
    fn default() -> Self {
        Self::new()
    }
}

impl DirtyCacheLine {
    pub fn new() -> Self {
        DirtyCacheLine {
            unordered_writes: Vec::new(),
            ordered_writes: Vec::new(),
            flushed_index: 0,
        }
    }

    pub fn flush_all(&mut self) {
        self.flushed_index = self.ordered_writes.len();
    }

    pub fn all_writes(&self) -> &[MemoryWrite] {
        &self.ordered_writes
    }

    pub fn flushed_writes(&self) -> &[MemoryWrite] {
        &self.ordered_writes[0..self.flushed_index]
    }

    pub fn unflushed_writes(&self) -> &[MemoryWrite] {
        &self.ordered_writes[self.flushed_index..]
    }

    fn drain_flushed_writes(&mut self) -> std::vec::Drain<'_, MemoryWrite> {
        let idx = self.flushed_index;
        self.flushed_index = 0;
        self.ordered_writes.drain(0..idx)
    }

    /// Do any pending writes overlap with an access at the specified address and size?
    pub fn overlaps_access(&self, address: usize, size: usize) -> bool {
        let access_range = address..(address + size);
        self.ordered_writes
            .iter()
            .any(|w| !range_overlap(&w.address_range(), &access_range).is_empty())
    }
}

/// Size of a x86 cache line.
pub const CACHELINE_SIZE: usize = 64;
/// Size of chunks evicted from WC buffers. See Intel manual Vol. 3A, §12.3.1
const WC_CHUNK_SIZE: usize = 8;

pub struct X86PersistentMemory {
    pub image: MemoryImageMmap,
    options: CrashImageGeneratorOptions,
    pending_lines: HashSet<usize>,
    /// Counter for global ordering of cached writes.
    write_counter: u64,
    /// maps line number (== address / CACHELINE_SIZE) to OrderedWriteLine
    pub unpersisted_content: HashMap<usize, DirtyCacheLine>,
    /// eADR simulation: strongly ordered cached writes
    pub global_ordered_writes: Vec<MemoryWrite>,
}

impl X86PersistentMemory {
    pub fn new(image: MemoryImageMmap, options: CrashImageGeneratorOptions) -> Result<Self> {
        Ok(X86PersistentMemory {
            image,
            options,
            pending_lines: HashSet::new(),
            write_counter: 0,
            unpersisted_content: HashMap::new(),
            global_ordered_writes: Vec::new(),
        })
    }

    /// Try to clone the memory content. Can fail due to I/O errors.
    pub fn try_clone(&self) -> Result<Self> {
        Ok(X86PersistentMemory {
            image: self.image.try_clone()?,
            options: self.options.clone(),
            pending_lines: self.pending_lines.clone(),
            write_counter: self.write_counter,
            unpersisted_content: self.unpersisted_content.clone(),
            global_ordered_writes: self.global_ordered_writes.clone(),
        })
    }

    pub fn memory_content(&self) -> &[u8] {
        &self.image
    }

    pub fn pmem_len(&self) -> usize {
        self.image.len()
    }

    pub fn write(&mut self, address: usize, value: &[u8], non_temporal: bool, metadata: &Metadata) {
        // test to see if we even get larger stores
        assert!(matches!(value.len(), 1 | 2 | 4 | 8));
        let address_stop = address + value.len();
        let split_address_ranges = {
            let start = address - address % 8;
            let stop = if address_stop % 8 == 0 {
                address_stop
            } else {
                address_stop + 8 - (address_stop % 8)
            };
            (start..stop)
                .step_by(8)
                .map(|a| max(a, address)..min(a + 8, address_stop))
        };

        for address_range in split_address_ranges {
            let line_number = address_range.start / CACHELINE_SIZE;
            let line = self
                .unpersisted_content
                .entry(line_number)
                .or_insert_with(DirtyCacheLine::new);
            let write = MemoryWrite {
                address_start: address_range.start,
                value: value[(address_range.start - address)..(address_range.end - address)].into(),
                metadata: metadata.clone(),
                counter: self.write_counter,
            };
            self.write_counter += 1;

            if non_temporal {
                // Note: NT-stores to a line present in the caches will cause an eviction.
                // However, due to the weak ordering of NT-stores, this behavior is not well-defined.
                // To be conservative, we thus do not treat NT-stores as cache flushes.
                line.unordered_writes.push(write);
                self.pending_lines.insert(line_number);
            } else {
                match self.options.cache_mode {
                    CacheMode::Volatile => line.ordered_writes.push(write.clone()),
                    CacheMode::Persistent => self.global_ordered_writes.push(write),
                }
            }
        }
    }

    // TODO: what do we need flush_writes_limit for?
    pub fn clwb(&mut self, address: usize, flush_writes_limit: Option<usize>) {
        let line_number = address / CACHELINE_SIZE;
        if let Some(line) = self.unpersisted_content.get_mut(&line_number) {
            self.pending_lines.insert(line_number);
            if let Some(limit) = flush_writes_limit {
                line.flushed_index = limit;
            } else {
                line.flush_all();
            }
        }
    }

    pub fn fence(&mut self) {
        // A fence consumes all pending lines.
        let pending_lines = std::mem::take(&mut self.pending_lines);
        for line in pending_lines {
            self.fence_line(line);
        }
        for write in self.global_ordered_writes.drain(..) {
            write.apply_to(&mut self.image);
        }
    }

    pub fn fence_line(&mut self, line: usize) {
        if let Some(content) = self.unpersisted_content.get_mut(&line) {
            assert!(content.flushed_index > 0 || !content.unordered_writes.is_empty());
            // Note: We order (weak) NT-stores after all cached stores here.
            let mut unordered_writes = std::mem::take(&mut content.unordered_writes);
            for write in content
                .drain_flushed_writes()
                .chain(unordered_writes.drain(..))
            {
                write.apply_to(&mut self.image);
            }
            if content.ordered_writes.is_empty() {
                self.unpersisted_content.remove(&line);
            }
            self.pending_lines.remove(&line);
        } else {
            unreachable!();
        }
    }

    pub fn persist_unpersisted(&mut self) {
        let lines: Vec<usize> = self.unpersisted_content.keys().copied().collect();
        for line_number in lines {
            self.clwb(line_number * CACHELINE_SIZE, None);
        }
        self.fence();
        assert!(self.unpersisted_content.is_empty());
        assert!(self.pending_lines.is_empty());
    }

    pub fn print_unpersisted(&self) {
        let mut lines: Vec<(&usize, &DirtyCacheLine)> = self.unpersisted_content.iter().collect();
        lines.sort_by_key(|(line_number, _)| *line_number);
        for (line_number, line) in lines {
            println!(
                "unpersisted line {}:\n  ordered: {:?}\n  unordered: {:?}",
                *line_number, line.ordered_writes, line.unordered_writes
            );
        }
    }

    /// Hash the memory contents with blake3.
    pub fn blake3(&self) -> blake3::Hash {
        blake3::hash(&self.image)
    }

    /// Generate crash images that can occur on an eADR system (persistent caches).
    pub fn generate_eadr_crash_images(
        &self,
        include_lines: HashSet<usize>,
        mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    ) -> Result<()> {
        // Generate a crash image for each write in sequence if it is read by the recovery.
        let mut image = self.image.try_clone()?;
        for (i, write) in self.global_ordered_writes.iter().enumerate() {
            write.apply_to(&mut image);
            if include_lines.contains(&(write.address_start / CACHELINE_SIZE)) {
                let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                    strict_subset_lines: None,
                    write_limit: Some(i + 1),
                    // Dirty lines are all lines touched by later writes.
                    dirty_lines: (&self.global_ordered_writes[(i + 1)..])
                        .iter()
                        .map(|w| w.line())
                        .collect::<HashSet<_>>()
                        .drain()
                        .collect(),
                };
                yield_image(&image, crash_persistence_type)?;
            }
        }
        Ok(())
    }

    /// Generate crash images for weakly-ordered NT stores.
    pub fn generate_unordered_store_crash_images(
        &self,
        include_lines: HashSet<usize>,
        rng: &mut fastrand::Rng,
        mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    ) -> Result<()> {
        // Filter out lines that do not contain unordered stores.
        let include_lines: Vec<usize> = include_lines
            .iter()
            .copied()
            .filter(|line| {
                !self
                    .unpersisted_content
                    .get(line)
                    .unwrap()
                    .unordered_writes
                    .is_empty()
            })
            .collect();
        // Select random subsets of lines with NT stores.
        let random_subsets =
            random_subsets_limit(rng, self.options.max_subsets_log2, &include_lines);
        for lines in random_subsets {
            let mut image = self.image.try_clone()?;
            // Assume that there are no overlapping stores (performance!) and apply all writes to that line.
            for write in lines
                .iter()
                .flat_map(|l| self.unpersisted_content[l].unordered_writes.iter())
            {
                write.apply_to(&mut image);
            }
            let mut dirty_lines: HashSet<usize> = self
                .unpersisted_content
                .keys()
                .copied()
                .collect::<HashSet<_>>()
                .difference(&lines.iter().copied().collect())
                .copied()
                .collect();
            let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                strict_subset_lines: Some(lines.clone()),
                write_limit: None,
                dirty_lines: dirty_lines.iter().copied().collect(),
            };
            yield_image(&image, crash_persistence_type)?;

            // Now mutate the image by removing random parts of the write, simulating 8 byte WC chunks.
            let mutate_bitvec = random_bitvec(rng, lines.len() * WC_CHUNK_SIZE);
            for idx in mutate_bitvec.iter_ones() {
                let line_idx = idx / WC_CHUNK_SIZE;
                let chunk_idx = idx % WC_CHUNK_SIZE;
                let chunk_addr = line_idx * CACHELINE_SIZE + chunk_idx * WC_CHUNK_SIZE;
                let mem_range = chunk_addr..(chunk_addr + WC_CHUNK_SIZE);
                image[mem_range.clone()].copy_from_slice(&self.image[mem_range]);
                dirty_lines.insert(line_idx);
            }
            let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                strict_subset_lines: Some(lines.clone()),
                write_limit: None,
                dirty_lines: dirty_lines.iter().copied().collect(),
            };
            yield_image(&image, crash_persistence_type)?;
        }
        Ok(())
    }

    /// Generate crash images for strongly-ordered cached stores without eADR.
    pub fn generate_ordered_store_crash_images(
        &self,
        include_lines: HashSet<usize>,
        rng: &mut fastrand::Rng,
        mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    ) -> Result<()> {
        // Filter out lines that do not contain ordered stores.
        let include_lines: Vec<usize> = include_lines
            .iter()
            .copied()
            .filter(|line| !self.unpersisted_content[line].ordered_writes.is_empty())
            .collect();
        // Select random subsets of lines with ordered stores.
        let random_subsets =
            random_subsets_limit(rng, self.options.max_subsets_log2, &include_lines);
        for lines in random_subsets {
            // Collect all writes to these lines.
            let mut all_writes: Vec<&MemoryWrite> = lines
                .iter()
                .flat_map(|line| self.unpersisted_content[line].ordered_writes.iter())
                .collect();
            all_writes.sort_by_key(|w| w.counter);

            // For this sequence of writes to the selected lines, select N cutoffs and yield images with these writes.
            for write_limit in rng
                .choose_multiple(
                    1..(all_writes.len() - 1),
                    self.options.max_partial_write_count as usize,
                )
                .iter()
                .copied()
                .chain(std::iter::once(all_writes.len() - 1))
            {
                let mut image = self.image.try_clone()?;
                for write in &all_writes[0..write_limit] {
                    write.apply_to(&mut image);
                }
                let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                    strict_subset_lines: Some(lines.clone()),
                    write_limit: Some(write_limit),
                    // Dirty lines are all lines that are not (fully) persisted in this image.
                    // First, all lines that are not in `lines` at all.
                    dirty_lines: self
                        .unpersisted_content
                        .keys()
                        .copied()
                        .collect::<HashSet<_>>()
                        .difference(&lines.iter().copied().collect())
                        .copied()
                        .collect::<HashSet<_>>()
                        // Then, all lines that are partially included (i.e., not with all writes).
                        .union(
                            &lines
                                .iter()
                                .copied()
                                .filter(|line| {
                                    self.unpersisted_content[line]
                                        .ordered_writes
                                        .last()
                                        .unwrap()
                                        .counter
                                        > all_writes[write_limit - 1].counter
                                })
                                .collect(),
                        )
                        .copied()
                        .collect(),
                };
                yield_image(&image, crash_persistence_type)?;
            }
        }
        Ok(())
    }
}

fn range_overlap<T>(r1: &Range<T>, r2: &Range<T>) -> Range<T>
where
    T: std::cmp::Ord + Copy,
{
    Range {
        start: max(r1.start, r2.start),
        end: min(r1.end, r2.end),
    }
}
