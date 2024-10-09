use std::cmp::{max, min};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use anyhow::Result;
use serde::Serialize;
use vinter_common::{CrashPersistenceType, IncludeNT};

use crate::config::{CacheMode, CrashImageGeneratorOptions};
use crate::set::{random_bitvec, random_subsets_limit};
use crate::{MemoryImage, MemoryImageMmap};

trait Store {
    /// Start address of this store.
    fn address_start(&self) -> usize;

    /// End address of this store.
    fn address_end(&self) -> usize;

    /// Range of addresses of this store.
    fn address_range(&self) -> Range<usize> {
        self.address_start()..self.address_end()
    }

    /// Apply this store to the memory image.
    fn apply_to(&self, image: &mut [u8]);
}

/// Represents a single strongly-ordered cached store.
#[derive(Clone, Debug)]
struct CachedStore {
    address: usize,
    value: Box<[u8]>,
    /// Counter for sorting strongly-ordered cached writes.
    counter: u64,
}

/// Represents coalesced NT stores.
#[derive(Clone, Debug)]
struct NTStores {
    /// Line number of these stores (address / 64)
    line_number: usize,
    /// Written data
    data: [u8; 64],
    /// Bit vector with validity of each byte in data.
    valid: u64,
}

/// An item in a sequence of stores to a single cache line.
#[derive(Clone, Debug)]
enum SeqStore {
    /// A cached store that neighbors only other cached stores (or combined stores).
    CachedStore(CachedStore),
    /// NT Stores with no preceding cached stores.
    NTStores(NTStores),
    /// A cached store followed by NT stores.
    /// The NT stores are implicitly ordered by the preceding cached store.
    CachedThenNT(CachedStore, NTStores),
}

impl Store for CachedStore {
    fn address_start(&self) -> usize {
        self.address
    }

    fn address_end(&self) -> usize {
        self.address + self.value.len()
    }

    fn apply_to(&self, image: &mut [u8]) {
        image[self.address_range()].copy_from_slice(&self.value);
    }
}

impl NTStores {
    fn new(line_number: usize) -> NTStores {
        NTStores {
            line_number,
            data: [0; 64],
            valid: 0,
        }
    }

    /// Write data to this cache line. Return true if any data was overwritten.
    fn write(&mut self, offset: usize, data: &[u8]) -> bool {
        let end = offset + data.len();
        assert!(end <= CACHELINE_SIZE);
        self.data[offset..end].copy_from_slice(data);

        let mut overwrite = false;
        for i in offset..end {
            overwrite |= self.valid & (1u64 << i) != 0;
            self.valid |= 1u64 << i;
        }
        overwrite
    }
}

impl Store for NTStores {
    fn address_start(&self) -> usize {
        self.line_number * CACHELINE_SIZE
    }

    fn address_end(&self) -> usize {
        self.address_start() + CACHELINE_SIZE
    }

    fn apply_to(&self, image: &mut [u8]) {
        for (i, (image_byte, data_byte)) in image[self.address_range()]
            .iter_mut()
            .zip(self.data)
            .enumerate()
        {
            if self.valid & (1u64 << i) != 0 {
                *image_byte = data_byte;
            }
        }
    }
}

impl SeqStore {
    /// Return the line number this store is in.
    fn line_number(&self) -> usize {
        match self {
            SeqStore::CachedStore(c) => c.address_start() / CACHELINE_SIZE,
            SeqStore::NTStores(n) => n.line_number,
            SeqStore::CachedThenNT(_, n) => n.line_number,
        }
    }

    /// Does this store have a non-temporal component?
    fn is_nt(&self) -> bool {
        match self {
            SeqStore::CachedStore(..) => false,
            _ => true,
        }
    }

    /// Returns the counter for cached stores, or 0.
    fn counter(&self) -> u64 {
        match self {
            SeqStore::CachedStore(c) => c.counter,
            SeqStore::NTStores(_) => 0,
            SeqStore::CachedThenNT(c, _) => c.counter,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DirtyCacheLine {
    stores: Vec<SeqStore>,
    /// everything up until but excluding this index in `stores` has been marked for flushing
    flushed_index: usize,
}

macro_rules! seq_stores_iter_to_stores_iter {
    ($store_type:ty, $wrap:expr, $iter:expr, $len:expr) => {{
        use std::iter::once;
        $iter.flat_map(|ss| match ss {
            SeqStore::CachedStore(s) => {
                Box::new(once($wrap(s))) as Box<dyn Iterator<Item = $store_type>>
            }
            SeqStore::NTStores(s) => {
                Box::new(once($wrap(s))) as Box<dyn Iterator<Item = $store_type>>
            }
            SeqStore::CachedThenNT(c, n) => Box::new(once($wrap(c)).chain(once($wrap(n))))
                as Box<dyn Iterator<Item = $store_type>>,
        })
    }};
}

impl DirtyCacheLine {
    /// Set all cached stores in this line as flushed.
    fn flush_all(&mut self) {
        self.flushed_index = self.stores.len();
    }

    /// Drain all flushed or NT stores from this line.
    fn drain_flushed_stores(&mut self) -> impl Iterator<Item = Box<dyn Store + '_>> {
        let idx = self.flushed_index;
        self.flushed_index = 0;
        seq_stores_iter_to_stores_iter!(
            Box<dyn Store>,
            |s| Box::new(s) as Box<dyn Store>,
            self.stores.drain(0..idx),
            idx
        )
    }

    /// Push NT stores to this cache line.
    /// Precondition: there are no trailing NT stores.
    fn push_nt(&mut self, n: NTStores) {
        let ss = match self.stores.pop() {
            None => SeqStore::NTStores(n),
            Some(SeqStore::CachedStore(c)) => SeqStore::CachedThenNT(c, n),
            // Other cases should fold into the previous trailing NT stores.
            _ => unreachable!(),
        };
        self.stores.push(ss);
    }

    /// Push a cached store to this cache line.
    fn push_cached(&mut self, c: CachedStore) {
        self.stores.push(SeqStore::CachedStore(c));
    }

    /// Returns a mutable reference to a trailing NTStores, if there is one.
    fn trailing_nt_mut(&mut self) -> Option<&mut NTStores> {
        match self.stores.last_mut() {
            Some(SeqStore::NTStores(n)) => Some(n),
            Some(SeqStore::CachedThenNT(_, n)) => Some(n),
            _ => None,
        }
    }

    /// Return an iterator over this line's stores.
    fn iter_stores(&self) -> impl Iterator<Item = &dyn Store> {
        seq_stores_iter_to_stores_iter!(
            &dyn Store,
            |s| s as &dyn Store,
            self.stores.iter(),
            self.stores.len()
        )
    }

    /// Does this line have any stores?
    fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }

    /// Are there any NT stores to this line?
    fn has_nt_stores(&self) -> bool {
        self.stores.iter().any(|s| s.is_nt())
    }

    /// Do any pending writes overlap with an access at the specified address and size?
    pub fn overlaps_access(&self, address: usize, size: usize) -> bool {
        let access_range = address..(address + size);
        // TODO: Not accurate for NT stores (range always 64 bytes)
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
    /// Counter for global ordering of cached writes.
    write_counter: u64,
    /// Value of `write_counter` at the last fence.
    fenced_until: u64,
    /// maps line number (== address / CACHELINE_SIZE) to dirty cache line
    pub dirty_lines: HashMap<usize, DirtyCacheLine>,
    pub warnings: Vec<Warning>,
}

impl X86PersistentMemory {
    pub fn new(image: MemoryImageMmap, options: CrashImageGeneratorOptions) -> Result<Self> {
        Ok(X86PersistentMemory {
            image,
            options,
            write_counter: 0,
            fenced_until: 0,
            dirty_lines: HashMap::new(),
            warnings: Vec::new(),
        })
    }

    /// Try to clone the memory content. Can fail due to I/O errors.
    pub fn try_clone(&self) -> Result<Self> {
        Ok(X86PersistentMemory {
            image: self.image.try_clone()?,
            options: self.options.clone(),
            write_counter: self.write_counter,
            fenced_until: self.fenced_until,
            dirty_lines: self.dirty_lines.clone(),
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
        let _ = trace_id;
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
            let split_value =
                &value[(address_range.start - address)..(address_range.end - address)];
            if non_temporal {
                let line = self.dirty_lines.entry(line_number).or_default();
                if let Some(n) = line.trailing_nt_mut() {
                    // TODO: Warning for overlapping NT writes
                    n.write(address_range.start % CACHELINE_SIZE, value);
                } else {
                    let mut n = NTStores::new(line_number);
                    n.write(address_range.start % CACHELINE_SIZE, value);
                    line.push_nt(n);
                }
                line.flushed_index = line.stores.len();
            } else {
                self.write_counter += 1;
                let line = self.dirty_lines.entry(line_number).or_default();
                line.push_cached(CachedStore {
                    address: address_range.start,
                    value: split_value.into(),
                    counter: self.write_counter,
                });
                if self.options.cache_mode == CacheMode::Persistent {
                    line.flushed_index = line.stores.len();
                }
            }
        }
    }

    pub fn clwb(&mut self, address: usize) {
        let line_number = address / CACHELINE_SIZE;
        if let Some(line) = self.dirty_lines.get_mut(&line_number) {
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
        let mut had_write = false;
        self.dirty_lines.retain(|_, line| {
            for write in line.drain_flushed_stores() {
                write.apply_to(&mut self.image);
                had_write = true;
            }
            !line.is_empty()
        });
        if !had_write {
            self.warnings.push(Warning {
                trace_id,
                what: WarningType::FenceWithoutPendingLines,
            });
        }
        // All remaining unflushed ordered writes are still guaranteed to be completed now.
        self.fenced_until = self.write_counter;
    }

    pub fn persist_unpersisted(&mut self) {
        let lines: Vec<usize> = self.dirty_lines.keys().copied().collect();
        for line_number in lines {
            self.clwb(line_number * CACHELINE_SIZE);
        }
        self.fence(0);
        assert!(self.dirty_lines.is_empty());
    }

    pub fn print_unpersisted(&self) {
        let mut lines: Vec<(&usize, &DirtyCacheLine)> = self.dirty_lines.iter().collect();
        lines.sort_by_key(|(line_number, _)| *line_number);
        for (line_number, line) in lines {
            println!("unpersisted line {}:\n  {:?}", *line_number, line);
        }
    }

    /// Generate crash images that can occur on an eADR system (persistent caches).
    // pub fn generate_eadr_crash_images(
    //     &self,
    //     include_lines: HashSet<usize>,
    //     mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    // ) -> Result<()> {
    //     // Find pending NT stores.
    //     let nt_lines: HashSet<usize> = include_lines
    //         .iter()
    //         .copied()
    //         .filter(|line| self.dirty_lines[line].has_nt_stores())
    //         .collect();
    //     // Generate a crash image for each write in sequence if it is read by the recovery.
    //     let mut image = self.image.try_clone()?;
    //     for (i, write) in self.global_ordered_writes.iter().enumerate() {
    //         write.apply_to(&mut image);
    //         if include_lines.contains(&(write.address_start / CACHELINE_SIZE)) {
    //             let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
    //                 strict_subset_lines: None,
    //                 write_limit: Some(i + 1),
    //                 // Dirty lines are all lines touched by later writes, plus those with NT stores.
    //                 dirty_lines: (&self.global_ordered_writes[(i + 1)..])
    //                     .iter()
    //                     .map(|w| w.line())
    //                     .collect::<HashSet<_>>()
    //                     .union(&nt_lines)
    //                     .copied()
    //                     .collect(),
    //             };
    //             yield_image(&image, crash_persistence_type)?;
    //         }
    //     }
    //     Ok(())
    // }

    // TODO: support eADR
    /// Generate crash images for strongly-ordered cached stores without eADR.
    pub fn generate_crash_images(
        &mut self,
        trace_id: usize,
        include_lines: HashSet<usize>,
        rng: &mut fastrand::Rng,
        mut yield_image: impl FnMut(&MemoryImageMmap, CrashPersistenceType) -> Result<()>,
    ) -> Result<()> {
        if include_lines.len() > self.options.max_subsets_log2 as usize {
            self.warnings.push(Warning {
                trace_id,
                what: WarningType::LineCombinationCutoffReached,
            });
        }
        let include_lines_vec: Vec<usize> = include_lines.iter().copied().collect();
        let random_subsets =
            random_subsets_limit(rng, self.options.max_subsets_log2, &include_lines_vec);
        for lines in random_subsets {
            // Collect all cached writes to these lines, keeping track of the last store of each line.
            let mut stores: Vec<(&SeqStore, bool)> = lines
                .iter()
                .flat_map(|line_idx| {
                    let line = &self.dirty_lines[line_idx];
                    let len = line.stores.len();
                    line.stores
                        .iter()
                        .enumerate()
                        .map(move |(i, store)| (store, i == len - 1))
                })
                .collect();
            stores.sort_by_key(|(s, _)| s.counter());

            // Collect trailing NT stores while walking through the stores.
            let mut trailing_nt_stores: HashMap<usize, (&NTStores, bool)> = HashMap::new();

            let mut dirty_lines: HashSet<usize> = self.dirty_lines.keys().copied().collect();

            let mut image = self.image.try_clone()?;
            for (i, &(store, last)) in stores.iter().enumerate() {
                match store {
                    SeqStore::CachedStore(c) => {
                        if let Some((n, _)) = trailing_nt_stores.remove(&store.line_number()) {
                            n.apply_to(&mut image);
                        }
                        c.apply_to(&mut image);
                        if last {
                            dirty_lines.remove(&store.line_number());
                        }
                    }
                    SeqStore::NTStores(n) => {
                        trailing_nt_stores.insert(n.line_number, (n, last));
                    }
                    SeqStore::CachedThenNT(c, n) => {
                        c.apply_to(&mut image);
                        trailing_nt_stores.insert(n.line_number, (n, last));
                    }
                }
                // Generate image with unfenced cached stores if there were any.
                if store.counter() > self.fenced_until {
                    let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                        strict_subset_lines: Some(lines.clone()),
                        write_limit: Some(i),
                        include_nt: IncludeNT::None,
                        dirty_lines: dirty_lines.iter().copied().collect(),
                    };
                    yield_image(&image, crash_persistence_type)?;
                }
                // Generate additional images with NT stores if there were any, and there were cached stores or we have seen all NT stores.
                if !trailing_nt_stores.is_empty()
                    && (store.counter() > self.fenced_until || i == stores.len() - 1)
                {
                    let mut nt_image = image.try_clone()?;
                    let mut nt_dirty_lines = dirty_lines.clone();
                    for (_, &(n, last)) in &trailing_nt_stores {
                        n.apply_to(&mut nt_image);
                        if last {
                            nt_dirty_lines.remove(&n.line_number);
                        }
                    }
                    let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                        strict_subset_lines: Some(lines.clone()),
                        write_limit: Some(i),
                        include_nt: IncludeNT::Full,
                        dirty_lines: nt_dirty_lines.iter().copied().collect(),
                    };
                    yield_image(&nt_image, crash_persistence_type)?;

                    // Now mutate the image by removing random parts of the write, simulating 8 byte WC chunks.
                    let mutate_bitvec =
                        random_bitvec(rng, trailing_nt_stores.len() * WC_CHUNK_SIZE);
                    for idx in mutate_bitvec.iter_ones() {
                        let line_idx = idx / WC_CHUNK_SIZE;
                        let chunk_idx = idx % WC_CHUNK_SIZE;
                        let chunk_addr = line_idx * CACHELINE_SIZE + chunk_idx * WC_CHUNK_SIZE;
                        let mem_range = chunk_addr..(chunk_addr + WC_CHUNK_SIZE);
                        nt_image[mem_range.clone()].copy_from_slice(&image[mem_range]);
                        nt_dirty_lines.insert(line_idx);
                    }
                    let crash_persistence_type = CrashPersistenceType::StrictSubsetPersisted {
                        strict_subset_lines: Some(lines.clone()),
                        write_limit: Some(i),
                        include_nt: IncludeNT::Partial,
                        dirty_lines: nt_dirty_lines.iter().copied().collect(),
                    };
                    yield_image(&nt_image, crash_persistence_type)?;
                }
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
