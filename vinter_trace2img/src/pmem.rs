use std::cmp::{max, min};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use anyhow::Result;
use serde::Serialize;
use vinter_common::CrashPersistenceType;

use crate::config::{CacheMode, CrashImageGeneratorOptions};
use crate::set::{random_bitvec, random_subsets_limit};
use crate::{MemoryImage, MemoryImageMmap};

#[derive(Debug, Clone)]
pub struct MemoryWrite {
    pub address_start: usize,
    pub value: Vec<u8>,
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

#[derive(Clone, Debug)]
pub enum DirtyCacheLine {
    /// Weakly ordered non-temporal stores.
    NTStores { stores: Vec<MemoryWrite> },
    /// Strongly ordered writes to cache.
    CachedStores {
        stores: Vec<MemoryWrite>,
        /// everything up until but excluding this index in `ordered_writes` has been marked for flushing
        flushed_index: usize,
    },
}

impl DirtyCacheLine {
    fn has_nt_stores(&self) -> bool {
        matches!(self, DirtyCacheLine::NTStores { .. })
    }

    fn has_cached_stores(&self) -> bool {
        matches!(self, DirtyCacheLine::CachedStores { .. })
    }

    /// Set all cached stores in this line as flushed.
    fn flush_all(&mut self) {
        match self {
            DirtyCacheLine::CachedStores {
                flushed_index,
                stores,
            } => *flushed_index = stores.len(),
            _ => (),
        }
    }

    /// Drain all flushed or NT stores from this line.
    fn drain_flushed_stores(&mut self) -> std::vec::Drain<'_, MemoryWrite> {
        match self {
            DirtyCacheLine::CachedStores {
                flushed_index,
                stores,
            } => {
                let idx = *flushed_index;
                *flushed_index = 0;
                stores.drain(0..idx)
            }
            DirtyCacheLine::NTStores { stores } => stores.drain(..),
        }
    }

    /// Return an iterator over this line's stores.
    fn iter_stores(&self) -> impl Iterator<Item = &MemoryWrite> {
        match self {
            DirtyCacheLine::NTStores { stores } => stores.iter(),
            DirtyCacheLine::CachedStores { stores, .. } => stores.iter(),
        }
    }

    /// Does this line have any stores?
    fn is_empty(&self) -> bool {
        match self {
            DirtyCacheLine::NTStores { stores } => stores.is_empty(),
            DirtyCacheLine::CachedStores { stores, .. } => stores.is_empty(),
        }
    }

    /// Do any pending writes overlap with an access at the specified address and size?
    pub fn overlaps_access(&self, address: usize, size: usize) -> bool {
        let access_range = address..(address + size);
        self.iter_stores()
            .any(|w| !range_overlap(&w.address_range(), &access_range).is_empty())
    }
}

#[derive(PartialEq, Eq, Hash, Clone, Copy, Debug, Serialize)]
pub enum WarningType {
    /// The trace contained clflush, whose ordering is not supported.
    ClflushOrderingNotImplemented,
    /// A non-temporal store to a dirty cache line.
    NTStoreAfterCachedStore,
    /// A cached store to a line with pending NT stores.
    CachedStoreAfterNTStore,
    /// There were too many dirty cache lines to generate all combinations.
    LineCombinationCutoffReached,
    /// There were too many NT stores to generate all combinations.
    NTLineCombinationCutoffReached,
    /// There were too many ordered stores to the selected cache lines to generate all combinations.
    PartialOrderedWriteCutoffReached,
    /// There were both NT stores and cached stores to different cache lines.
    MixedStores,
    /// Encountered a fence without current writes. Might indicate a performance bug.
    FenceWithoutPendingLines,
}

/// A warning is an inaccuracy in the model that might lead to missed bugs.
#[derive(PartialEq, Eq, Clone, Debug)]
pub struct Warning {
    pub trace_id: usize,
    pub what: WarningType,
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
    /// Value of `write_counter` at the last fence.
    fenced_until: u64,
    /// maps line number (== address / CACHELINE_SIZE) to dirty cache line
    pub unpersisted_content: HashMap<usize, DirtyCacheLine>,
    /// eADR simulation: strongly ordered cached writes
    pub global_ordered_writes: Vec<MemoryWrite>,
    pub warnings: Vec<Warning>,
}

impl X86PersistentMemory {
    pub fn new(image: MemoryImageMmap, options: CrashImageGeneratorOptions) -> Result<Self> {
        Ok(X86PersistentMemory {
            image,
            options,
            pending_lines: HashSet::new(),
            write_counter: 0,
            fenced_until: 0,
            unpersisted_content: HashMap::new(),
            global_ordered_writes: Vec::new(),
            warnings: Vec::new(),
        })
    }

    /// Try to clone the memory content. Can fail due to I/O errors.
    pub fn try_clone(&self) -> Result<Self> {
        Ok(X86PersistentMemory {
            image: self.image.try_clone()?,
            options: self.options.clone(),
            pending_lines: self.pending_lines.clone(),
            write_counter: self.write_counter,
            fenced_until: self.fenced_until,
            unpersisted_content: self.unpersisted_content.clone(),
            global_ordered_writes: self.global_ordered_writes.clone(),
            warnings: self.warnings.clone(),
        })
    }

    pub fn memory_content(&self) -> &[u8] {
        &self.image
    }

    pub fn pmem_len(&self) -> usize {
        self.image.len()
    }

    pub fn write(&mut self, trace_id: usize, address: usize, value: &[u8], non_temporal: bool) {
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
            let line_address = line_number * CACHELINE_SIZE;
            self.write_counter += 1;
            let write = MemoryWrite {
                address_start: address_range.start,
                value: value[(address_range.start - address)..(address_range.end - address)].into(),
                counter: self.write_counter,
            };

            if non_temporal {
                // NT-stores to a line present in the caches will cause an eviction.
                // Convert previous cached writes to a fake NT store so that NT crash images have the correct contents.
                if self
                    .unpersisted_content
                    .get(&line_number)
                    .map_or(false, |l| l.has_cached_stores())
                {
                    self.warnings.push(Warning {
                        trace_id,
                        what: WarningType::NTStoreAfterCachedStore,
                    });
                    let fake_write = MemoryWrite {
                        address_start: line_address,
                        value: self.read(line_address, CACHELINE_SIZE),
                        counter: self.write_counter,
                    };
                    self.unpersisted_content.insert(
                        line_number,
                        DirtyCacheLine::NTStores {
                            stores: vec![fake_write],
                        },
                    );
                }
                if let DirtyCacheLine::NTStores { stores } = self
                    .unpersisted_content
                    .entry(line_number)
                    .or_insert(DirtyCacheLine::NTStores { stores: Vec::new() })
                {
                    stores.push(write);
                } else {
                    unreachable!()
                }
                self.pending_lines.insert(line_number);
            } else {
                // Cached writes after NT stores force an ordering of the NT stores as well.
                // Clear NT stores and insert them as flushed 8 byte ordered stores.
                if self
                    .unpersisted_content
                    .get(&line_number)
                    .map_or(false, |l| l.has_nt_stores())
                {
                    self.warnings.push(Warning {
                        trace_id,
                        what: WarningType::CachedStoreAfterNTStore,
                    });
                    let data = self.read(line_address, CACHELINE_SIZE);
                    self.unpersisted_content.remove(&line_number);
                    self.write(trace_id, line_address, &data, false);
                    self.unpersisted_content
                        .get_mut(&line_number)
                        .unwrap() // line was inserted by write()
                        .flush_all();
                }
                if let DirtyCacheLine::CachedStores {
                    stores,
                    flushed_index,
                } = self.unpersisted_content.entry(line_number).or_insert(
                    DirtyCacheLine::CachedStores {
                        stores: Vec::new(),
                        flushed_index: 0,
                    },
                ) {
                    stores.push(write.clone());
                    if self.options.cache_mode == CacheMode::Persistent {
                        self.global_ordered_writes.push(write);
                        *flushed_index = stores.len();
                        self.pending_lines.insert(line_number);
                    }
                }
            }
        }
    }

    pub fn clwb(&mut self, address: usize) {
        let line_number = address / CACHELINE_SIZE;
        if let Some(line) = self.unpersisted_content.get_mut(&line_number) {
            self.pending_lines.insert(line_number);
            line.flush_all();
        }
    }

    pub fn clflush(&mut self, trace_id: usize, address: usize) {
        self.warnings.push(Warning {
            trace_id,
            what: WarningType::ClflushOrderingNotImplemented,
        });
        self.clwb(address);
    }

    pub fn fence(&mut self, trace_id: usize) {
        // A fence consumes all pending lines.
        let pending_lines = std::mem::take(&mut self.pending_lines);
        if pending_lines.is_empty() {
            self.warnings.push(Warning {
                trace_id,
                what: WarningType::FenceWithoutPendingLines,
            });
        }
        for line_number in pending_lines {
            self.fence_line(line_number);
        }
        // We keep track of ordered lines at cache line level as well, so we can just clear here.
        self.global_ordered_writes.clear();
        // All remaining unflushed ordered writes are still guaranteed to be completed now.
        self.fenced_until = self.write_counter;
    }

    fn fence_line(&mut self, line_number: usize) {
        if let Some(line) = self.unpersisted_content.get_mut(&line_number) {
            for write in line.drain_flushed_stores() {
                write.apply_to(&mut self.image);
            }
            if line.is_empty() {
                self.unpersisted_content.remove(&line_number);
            }
            self.pending_lines.remove(&line_number);
        } else {
            unreachable!();
        }
    }

    /// Read bytes within a single cache line.
    pub fn read(&self, address: usize, size: usize) -> Vec<u8> {
        let line_number = address / CACHELINE_SIZE;
        assert!(
            address + size <= self.image.len(),
            "read is within the image"
        );
        assert!(
            (address + size - 1) / CACHELINE_SIZE == line_number,
            "read does not cross cache lines"
        );
        let range = address..(address + size);
        let mut content: Vec<u8> = self.image[range.clone()].into();

        if let Some(line) = self.unpersisted_content.get(&line_number) {
            for write in line.iter_stores() {
                let overlap = range_overlap(&range, &write.address_range());
                if !overlap.is_empty() {
                    content[(overlap.start - address)..(overlap.end - address)].copy_from_slice(
                        &write.value[(overlap.start - write.address_start)
                            ..(overlap.end - write.address_start)],
                    );
                }
            }
        }

        content
    }

    pub fn persist_unpersisted(&mut self) {
        let lines: Vec<usize> = self.unpersisted_content.keys().copied().collect();
        for line_number in lines {
            self.clwb(line_number * CACHELINE_SIZE);
        }
        self.fence(0);
        assert!(self.unpersisted_content.is_empty());
        assert!(self.pending_lines.is_empty());
        assert!(self.global_ordered_writes.is_empty());
    }

    pub fn print_unpersisted(&self) {
        let mut lines: Vec<(&usize, &DirtyCacheLine)> = self.unpersisted_content.iter().collect();
        lines.sort_by_key(|(line_number, _)| *line_number);
        for (line_number, line) in lines {
            println!("unpersisted line {}:\n  {:?}", *line_number, line);
        }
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
        &mut self,
        trace_id: usize,
        include_lines: HashSet<usize>,
        rng: &mut fastrand::Rng,
        mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    ) -> Result<()> {
        // Filter out lines that do not contain unordered stores.
        let unordered_lines: Vec<usize> = include_lines
            .iter()
            .copied()
            .filter(|line| self.unpersisted_content[line].has_nt_stores())
            .collect();
        if include_lines.len() != unordered_lines.len() {
            self.warnings.push(Warning {
                trace_id,
                what: WarningType::MixedStores,
            });
        }
        if unordered_lines.len() > self.options.max_subsets_log2 as usize {
            self.warnings.push(Warning {
                trace_id,
                what: WarningType::NTLineCombinationCutoffReached,
            });
        }
        // Select random subsets of lines with NT stores.
        let random_subsets =
            random_subsets_limit(rng, self.options.max_subsets_log2, &unordered_lines);
        for lines in random_subsets {
            let mut image = self.image.try_clone()?;
            // Assume that there are no overlapping stores (performance!) and apply all writes to that line.
            for write in lines
                .iter()
                .flat_map(|l| self.unpersisted_content[l].iter_stores())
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
        &mut self,
        trace_id: usize,
        include_lines: HashSet<usize>,
        rng: &mut fastrand::Rng,
        mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    ) -> Result<()> {
        // Filter out lines that do not contain ordered stores.
        let include_lines: Vec<usize> = include_lines
            .iter()
            .copied()
            .filter(|line| self.unpersisted_content[line].has_cached_stores())
            .collect();
        if include_lines.len() > self.options.max_subsets_log2 as usize {
            self.warnings.push(Warning {
                trace_id,
                what: WarningType::LineCombinationCutoffReached,
            });
        }
        // Select random subsets of lines with ordered stores.
        let random_subsets =
            random_subsets_limit(rng, self.options.max_subsets_log2, &include_lines);
        for lines in random_subsets {
            // Collect all writes to these lines.
            let mut all_writes: Vec<&MemoryWrite> = lines
                .iter()
                .flat_map(|line| self.unpersisted_content[line].iter_stores())
                .collect();
            all_writes.sort_by_key(|w| w.counter);
            // Find the index of the first unfenced write.
            let unfenced_idx = all_writes
                .iter()
                .position(|w| w.counter > self.fenced_until)
                .unwrap_or(all_writes.len());

            if all_writes.len().saturating_sub(unfenced_idx + 1)
                > self.options.max_partial_write_count as usize
            {
                let warning = Warning {
                    trace_id,
                    what: WarningType::PartialOrderedWriteCutoffReached,
                };
                if self.warnings.last() != Some(&warning) {
                    self.warnings.push(warning);
                }
            }

            // For this sequence of writes to the selected lines, select N cutoffs and yield images with these writes.
            for write_limit in rng
                .choose_multiple(
                    std::cmp::max(unfenced_idx as usize, 1)..(all_writes.len()),
                    self.options.max_partial_write_count as usize,
                )
                .iter()
                .copied()
                .chain(std::iter::once(all_writes.len()))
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
                                        .iter_stores()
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
