use std::cmp::{max, min};
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::io::BufRead;
use std::ops::Range;

use anyhow::Result;
use bitvec::array::BitArray;
use bitvec::bitarr;
use bitvec::order::Lsb0;
use colored::{ColoredString, Colorize};
use itertools::Itertools;
use memory_image::{MemoryImage, MemoryImageMmap};
use serde::Serialize;
use vinter_common::trace::{PmemTraceEntry, TraceEntry};
use vinter_common::{
    config::{CacheMode, CrashImageGeneratorOptions},
    trace, CrashMetadata, IncludeNT, PMCrashPersistenceType,
};

use crate::set::random_subsets_limit;

/// A bitmap with accessed bits for every byte in a cacheline.
pub type CachelineBitmap = BitArray<[u64; 1]>;

/// A set of bytes that were accessed by stores.
#[derive(Clone, Debug)]
pub struct AccessedMemory {
    pub lines: HashMap<usize, CachelineBitmap>,
}

/// Converts a range of addresses to pairs of (line number, range within that line).
fn address_range_to_line_range(range: Range<usize>) -> impl Iterator<Item = (usize, Range<usize>)> {
    let min_line_number = range.start / CACHELINE_SIZE;
    let max_line_number = (range.end - 1) / CACHELINE_SIZE;
    (min_line_number..=max_line_number).map(move |line| {
        let byte_min = if line == min_line_number {
            range.start % CACHELINE_SIZE
        } else {
            0
        };
        let byte_max = if line == max_line_number {
            (range.end - 1) % CACHELINE_SIZE
        } else {
            CACHELINE_SIZE - 1
        };
        (line, byte_min..(byte_max + 1))
    })
}

impl AccessedMemory {
    /// Initialize with no accessed addresses.
    pub fn new() -> AccessedMemory {
        AccessedMemory {
            lines: HashMap::new(),
        }
    }

    /// Initialize from a trace file.
    /// Returns whether tracing was successful and the accessed memory.
    pub fn from_trace<R: BufRead>(file: R) -> Result<(bool, AccessedMemory)> {
        let mut success = false;
        let mut accessed = AccessedMemory::new();
        for entry in trace::parse_trace_file_bin(file) {
            match entry? {
                TraceEntry::Hypercall { action, .. } if action == "success" => {
                    success = true;
                }
                TraceEntry::Pmem { event, .. } => match event {
                    PmemTraceEntry::Read { address, size, .. } => {
                        let address = address as usize;
                        accessed.access_range(address..(address + size));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        Ok((success, accessed))
    }

    /// Initialize with all given cache lines accessed.
    pub fn from_lines(lines: impl Iterator<Item = usize>) -> AccessedMemory {
        AccessedMemory {
            lines: lines
                .map(|n| (n, bitarr![const u64, Lsb0; 1; 64]))
                .collect(),
        }
    }

    /// Mark the given range of addresses as accessed.
    pub fn access_range(&mut self, addr_range: Range<usize>) {
        for (line, range) in address_range_to_line_range(addr_range) {
            self.lines.entry(line).or_default()[range].fill(true);
        }
    }

    /// Returns an iterator over the accessed cache lines.
    pub fn lines(&self) -> impl Iterator<Item = usize> + ExactSizeIterator + '_ {
        self.lines.keys().copied()
    }

    /// Are there any accessed lines?
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Does any store to this dirty line touch accessed memory?
    pub fn line_overlaps_access(&self, line: &DirtyCacheLine) -> bool {
        line.iter_stores().any(|s| self.store_overlaps_access(s))
    }

    /// Does the given store touch accessed memory?
    fn store_overlaps_access(&self, store: &dyn Store) -> bool {
        if let Some(bitmap) = self.lines.get(&store.line_number()) {
            (store.access_bitmap() & bitmap).any()
        } else {
            false
        }
    }

    /// Calculate self ∪ other
    pub fn union(self, other: &AccessedMemory) -> AccessedMemory {
        let mut result = self;
        for (&line, bits_other) in other.lines.iter() {
            let bits = result.lines.entry(line).or_default();
            *bits |= bits_other;
        }
        result
    }
}
trait Store {
    /// Start address of this store.
    fn address_start(&self) -> usize;

    /// End address of this store.
    fn address_end(&self) -> usize;

    /// Range of addresses of this store.
    fn address_range(&self) -> Range<usize> {
        self.address_start()..self.address_end()
    }

    /// Which bytes of a cacheline are accessed by this store?
    fn access_bitmap(&self) -> CachelineBitmap;

    /// Line number of this store.
    fn line_number(&self) -> usize {
        self.address_start() / CACHELINE_SIZE
    }

    /// Apply this store to the memory image.
    fn apply_to(&self, image: &mut MemoryImageMmap);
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
    /// The individual stores to this line as (offset, data), for partial NT images.
    stores: Vec<(usize, Box<[u8]>)>,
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

    fn apply_to(&self, image: &mut MemoryImageMmap) {
        let range = self.address_range();
        image[range.clone()].copy_from_slice(&self.value);
        image.invalidate_hash(range);
    }

    fn access_bitmap(&self) -> CachelineBitmap {
        let mut bits = CachelineBitmap::new([0]);
        let start = self.address % CACHELINE_SIZE;
        let end = start + self.value.len();
        bits[start..end].fill(true);
        bits
    }
}

impl NTStores {
    fn new(line_number: usize) -> NTStores {
        NTStores {
            line_number,
            data: [0; 64],
            valid: 0,
            stores: Vec::new(),
        }
    }

    /// Write data to this cache line. Return true if any data was overwritten.
    fn write(&mut self, offset: usize, data: &[u8]) -> bool {
        let end = offset + data.len();
        assert!(end <= CACHELINE_SIZE);
        self.data[offset..end].copy_from_slice(data);
        self.stores.push((offset, Box::from(data)));

        let mut overwrite = false;
        for i in offset..end {
            overwrite |= self.valid & (1u64 << i) != 0;
            self.valid |= 1u64 << i;
        }
        overwrite
    }

    /// Returns the indices of all stores that were accessed.
    fn accessed_store_idx(&self, accessed: &AccessedMemory) -> Vec<usize> {
        self.stores
            .iter()
            .enumerate()
            .filter(|&(_, (offset, store))| {
                let start = *offset;
                let end = start + store.len();
                accessed
                    .lines
                    .get(&self.line_number)
                    .map(|accessed_bytes| accessed_bytes[start..end].any())
                    .unwrap_or(false)
            })
            .map(|tuple| tuple.0)
            .collect()
    }

    /// Create a new NTStores that applies stores until the nth store on top of base_data.
    /// The returned NTStores will always overwrite all 64 bytes, allowing reuse of one image.
    fn as_partial(&self, base_data: &[u8], n: usize) -> NTStores {
        let mut data: [u8; 64] = base_data.try_into().unwrap();
        let stores: Vec<(usize, Box<[u8]>)> = self.stores.iter().cloned().take(n).collect();
        for (offset, store) in &stores {
            let start = *offset;
            let end = start + store.len();
            data[start..end].copy_from_slice(store);
        }
        NTStores {
            line_number: self.line_number,
            data,
            valid: u64::MAX,
            stores,
        }
    }
}

impl Store for NTStores {
    fn address_start(&self) -> usize {
        self.line_number * CACHELINE_SIZE
    }

    fn address_end(&self) -> usize {
        self.address_start() + CACHELINE_SIZE
    }

    fn apply_to(&self, image: &mut MemoryImageMmap) {
        let range = self.address_range();
        for (i, (image_byte, data_byte)) in
            image[range.clone()].iter_mut().zip(self.data).enumerate()
        {
            if self.valid & (1u64 << i) != 0 {
                *image_byte = data_byte;
            }
        }
        image.invalidate_hash(range);
    }

    fn access_bitmap(&self) -> CachelineBitmap {
        CachelineBitmap::new([self.valid])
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
    pub fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }

    /// Are there any NT stores to this line?
    pub fn has_nt_stores(&self) -> bool {
        self.stores.iter().any(|s| s.is_nt())
    }

    /// Are there any cached stores to this line?
    pub fn has_cached_stores(&self) -> bool {
        self.stores.iter().any(|s| !s.is_nt())
    }

    /// Do any pending writes overlap with an access at the specified address and size?
    pub fn overlaps_access(&self, address: usize, size: usize) -> bool {
        let access_range = address..(address + size);
        // TODO: Not accurate for NT stores (range always 64 bytes)
        self.iter_stores()
            .any(|w| !range_overlap(&w.address_range(), &access_range).is_empty())
    }
}

struct DisplayLine {
    line: [Option<u8>; 64],
    accessed: Option<CachelineBitmap>,
}

impl DisplayLine {
    fn new(accessed: Option<CachelineBitmap>) -> DisplayLine {
        DisplayLine {
            line: [None; 64],
            accessed,
        }
    }

    fn display_store(
        &mut self,
        f: &mut std::fmt::Formatter<'_>,
        offset: usize,
        value: &[u8],
    ) -> std::fmt::Result {
        let line = &mut self.line;
        let accessed = |off: usize, s: ColoredString| {
            if let Some(true) = self.accessed.map(|bits| bits[off]) {
                s.on_cyan()
            } else {
                s
            }
        };
        macro_rules! print_state {
            ($range:expr) => {
                for (off, state) in $range.zip(line[$range].iter()) {
                    if let Some(byte) = state {
                        write!(f, "{}", accessed(off, format!("{:02x}", byte).into()))?;
                    } else {
                        write!(f, "{}", accessed(off, "__".bright_black()))?;
                    }
                }
            };
        }
        print_state!(0..offset);
        for ((off, state), &byte) in (offset..).zip(line[offset..].iter_mut()).zip(value.iter()) {
            *state = Some(byte);
            write!(f, "{}", accessed(off, format!("{:02x}", byte).bright_red()))?;
        }
        print_state!((offset + value.len())..line.len());
        Ok(())
    }
}

pub struct DisplayDirtyCacheLine<'a> {
    pub line: &'a DirtyCacheLine,
    pub accessed: Option<CachelineBitmap>,
}

impl Display for DisplayDirtyCacheLine<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut display_line = DisplayLine::new(self.accessed);
        let max_counter = self
            .line
            .stores
            .iter()
            .map(|seq_store| seq_store.counter())
            .max()
            .unwrap_or(0);
        let counter_width = max_counter.ilog10() as usize + 1;
        let print_cached = |f: &mut std::fmt::Formatter<'_>,
                            display_line: &mut DisplayLine,
                            cached: &CachedStore| {
            let offset = cached.address % CACHELINE_SIZE;
            write!(
                f,
                "   offset {:>2} counter {:width$} data ",
                offset,
                cached.counter,
                width = counter_width
            )?;
            display_line.display_store(f, offset, &cached.value)?;
            writeln!(f, "")?;
            Ok(())
        };
        let print_nt =
            |f: &mut std::fmt::Formatter<'_>, display_line: &mut DisplayLine, nt: &NTStores| {
                for (offset, value) in nt.stores.iter() {
                    write!(
                        f,
                        "NT offset {:>2}         {:width$} data ",
                        offset,
                        "",
                        width = counter_width
                    )?;
                    display_line.display_store(f, *offset, value)?;
                    writeln!(f, "")?;
                }
                Ok(())
            };
        for (i, seq_store) in self.line.stores.iter().enumerate() {
            if self.line.flushed_index > 0 && i == self.line.flushed_index {
                writeln!(f, "Flush")?;
            }
            match seq_store {
                SeqStore::CachedStore(cached) => {
                    print_cached(f, &mut display_line, cached)?;
                }
                SeqStore::NTStores(nt) => {
                    print_nt(f, &mut display_line, nt)?;
                }
                SeqStore::CachedThenNT(cached, nt) => {
                    print_cached(f, &mut display_line, cached)?;
                    print_nt(f, &mut display_line, nt)?;
                }
            }
        }
        if self.line.stores.len() == self.line.flushed_index {
            writeln!(f, "Flush")?;
        }
        Ok(())
    }
}

impl Display for DirtyCacheLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        DisplayDirtyCacheLine {
            line: self,
            accessed: None,
        }
        .fmt(f)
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
    /// There were dirty cache lines that were read at the last fence, but not at the current one.
    HeuristicReadsSetShrinkedButDirty,
    /// The replay image does not match the original image on record.
    ReplayImageMissmatch,
}

/// A warning is an inaccuracy in the model that might lead to missed bugs.
#[derive(PartialEq, Eq, Clone, Debug)]
pub struct Warning {
    pub trace_id: usize,
    pub what: WarningType,
}

/// Size of a x86 cache line.
pub const CACHELINE_SIZE: usize = 64;

pub struct X86PersistentMemory {
    pub image: MemoryImageMmap,
    options: CrashImageGeneratorOptions,
    /// Places where partial NT images should be generated.
    nt_crashes: Option<HashMap<usize, Vec<CrashMetadata>>>,
    /// Counter for global ordering of cached writes.
    write_counter: u64,
    /// Value of `write_counter` at the last fence.
    fenced_until: u64,
    /// maps line number (== address / CACHELINE_SIZE) to dirty cache line
    pub dirty_lines: HashMap<usize, DirtyCacheLine>,
    pub warnings: Vec<Warning>,
}

impl X86PersistentMemory {
    pub fn new(
        image: MemoryImageMmap,
        options: CrashImageGeneratorOptions,
        nt_crashes: Option<Vec<CrashMetadata>>,
    ) -> Result<Self> {
        let nt_crashes = nt_crashes.map(|n| {
            n.into_iter()
                .chunk_by(|crash| crash.fence_id)
                .into_iter()
                .map(|(fence_id, group)| (fence_id, group.collect_vec()))
                .collect()
        });
        Ok(X86PersistentMemory {
            image,
            options,
            nt_crashes,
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
            nt_crashes: self.nt_crashes.clone(),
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
            println!("unpersisted line {}:\n{}", *line_number, line);
        }
    }

    /// Generate crash images for strongly-ordered cached stores without eADR.
    pub fn generate_crash_images(
        &mut self,
        trace_id: usize,
        accessed_lines: AccessedMemory,
        rng: &mut fastrand::Rng,
        mut yield_image: impl FnMut(&MemoryImageMmap, Vec<PMCrashPersistenceType>) -> Result<()>,
    ) -> Result<()> {
        let include_lines = self
            .dirty_lines
            .iter()
            .filter(|(_, line)| accessed_lines.line_overlaps_access(line))
            .map(|(&idx, _)| idx)
            .collect::<HashSet<usize>>();
        let random_subsets = {
            // For eADR, only generate random subsets for NT stores.
            let subset_lines: Vec<usize> = match self.options.cache_mode {
                CacheMode::Volatile => include_lines.iter().copied().collect(),
                CacheMode::Persistent => include_lines
                    .iter()
                    .copied()
                    .filter(|l| self.dirty_lines[l].has_nt_stores())
                    .collect(),
            };
            if subset_lines.len() > self.options.max_subsets_log2 as usize {
                self.warnings.push(Warning {
                    trace_id,
                    what: WarningType::LineCombinationCutoffReached,
                });
            }
            random_subsets_limit(rng, self.options.max_subsets_log2, &subset_lines)
        };
        let mut subset_gen = SubsetGen::new(
            match self.options.cache_mode {
                CacheMode::Volatile => SubsetGenMode::VolatileCache,
                CacheMode::Persistent => SubsetGenMode::PersistentCache,
            },
            random_subsets
                .iter()
                .map(|v| v.iter().copied().collect())
                .collect(),
            self.image.try_clone()?,
            self.dirty_lines.keys().copied().collect(),
        );
        // For eADR, we need to consider stores from all lines with cached stores.
        let eadr_extra_lines = match self.options.cache_mode {
            CacheMode::Volatile => HashSet::new(),
            CacheMode::Persistent => self
                .dirty_lines
                .iter()
                .filter(|(_, line)| line.has_cached_stores())
                .map(|(&idx, _)| idx)
                .collect(),
        };
        // Collect all cached writes to these lines, keeping track of the last store of each line.
        let mut stores: Vec<(&SeqStore, bool)> = include_lines
            .union(&eadr_extra_lines)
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
        for (i, &(store, last)) in stores.iter().enumerate() {
            let store_accessed = match store {
                SeqStore::CachedStore(c) => {
                    if let Some((n, _)) = trailing_nt_stores.remove(&store.line_number()) {
                        subset_gen.apply_store(n, false)?;
                    }
                    subset_gen.apply_store(c, last)?;
                    accessed_lines.store_overlaps_access(c)
                }
                SeqStore::NTStores(n) => {
                    trailing_nt_stores.insert(n.line_number, (n, last));
                    false
                }
                SeqStore::CachedThenNT(c, n) => {
                    subset_gen.apply_store(c, false)?;
                    trailing_nt_stores.insert(n.line_number, (n, last));
                    accessed_lines.store_overlaps_access(c)
                }
            };
            // Generate image with unfenced cached stores if there were any.
            if store.counter() > self.fenced_until && store_accessed {
                subset_gen.yield_images(Some(i), IncludeNT::None, &mut yield_image)?;
            }
            // Generate additional images with NT stores if there were any, and
            //  - this was the last unordered NT store or
            //  - there was a cached store.
            if !trailing_nt_stores.is_empty()
                && ((store.counter() == 0
                    && stores
                        .get(i + 1)
                        .map(|(s, _)| s.counter() > 0)
                        .unwrap_or(true))
                    || store.counter() > self.fenced_until)
            {
                let mut nt_subset_gen = subset_gen.lazy_clone();
                nt_subset_gen.set_mode(SubsetGenMode::NT);
                for (_, &(n, last)) in &trailing_nt_stores {
                    nt_subset_gen.apply_store(n, last)?;
                }
                nt_subset_gen.yield_images(Some(i), IncludeNT::Full, &mut yield_image)?;

                // Should we generate partial images at this particular crash?
                if let Some(crashes) = self.nt_crashes.as_ref().and_then(|m| m.get(&trace_id)) {
                    let nt_subsets = crashes
                        .iter()
                        .filter_map(|crash| match &crash.pm_persistence_type {
                            PMCrashPersistenceType::StrictSubsetPersisted {
                                write_limit: Some(write_limit),
                                persisted_lines,
                                ..
                            } if *write_limit == i => persisted_lines.as_ref(),
                            PMCrashPersistenceType::FullyPersisted {
                                persisted_lines, ..
                            } if i == stores.len() - 1 => Some(persisted_lines),
                            _ => None,
                        })
                        .map(|lines| HashSet::<usize>::from_iter(lines.iter().copied()))
                        .collect_vec();
                    if !nt_subsets.is_empty() {
                        // Remove pending NT stores that are not part of the subsets.
                        let nt_stores = trailing_nt_stores
                            .values()
                            .filter(|&(nt, _last)| {
                                nt_subsets
                                    .iter()
                                    .any(|subset| subset.contains(&nt.line_number))
                            })
                            .map(|&(nt, last)| {
                                (nt, last, subset_gen.read_latest_line(nt.line_number))
                            })
                            .collect_vec();
                        // Apply partial NT lines to exactly the indicated subsets.
                        let mut nt_subset_gen = subset_gen.with_groups(nt_subsets)?;
                        for multi_idx in nt_stores
                            .iter()
                            .map(|&(nt, ..)| {
                                // Always include "no stores" for each line.
                                std::iter::once(0).chain(
                                    nt.accessed_store_idx(&accessed_lines)
                                        .into_iter()
                                        .map(|idx| idx + 1),
                                )
                            })
                            .multi_cartesian_product()
                        {
                            for (&n, (nt, last, base_data)) in
                                multi_idx.iter().zip(nt_stores.iter())
                            {
                                nt_subset_gen.apply_store(
                                    &nt.as_partial(base_data, n),
                                    *last && n == nt.stores.len(),
                                )?;
                            }
                            nt_subset_gen.yield_images(
                                Some(i),
                                IncludeNT::Partial {
                                    write_limits: multi_idx
                                        .iter()
                                        .zip(nt_stores.iter())
                                        .map(|(&n, (nt, ..))| (nt.line_number, n))
                                        .collect(),
                                },
                                &mut yield_image,
                            )?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

struct SubsetGenItem {
    /// Which sets of lines does this item track?
    lines: Vec<HashSet<usize>>,
    image: MemoryImageMmap,
    /// Which lines are dirty in the image?
    dirty_lines: HashSet<usize>,
    /// Was this image modified since the last yield?
    dirty: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubsetGenMode {
    VolatileCache,
    PersistentCache,
    NT,
}

struct SubsetGen {
    groups: Vec<SubsetGenItem>,
    mode: SubsetGenMode,
}

struct SubsetGenClone<'a> {
    orig: &'a SubsetGen,
    modified: SubsetGen,
    /// Which lines were modified?
    modified_lines: HashSet<usize>,
    /// Which groups (by index) did we clone?
    cloned_idx: HashSet<usize>,
}

impl SubsetGenItem {
    /// Split this item into the subset the given line applies to, and the subset it does not apply to.
    fn partition(
        self,
        line_number: usize,
    ) -> Result<(Option<SubsetGenItem>, Option<SubsetGenItem>)> {
        let (lines_incl, lines_excl): (Vec<_>, Vec<_>) = self
            .lines
            .into_iter()
            .partition(|set| set.contains(&line_number));
        let (image_incl, image_excl) = match (lines_incl.is_empty(), lines_excl.is_empty()) {
            (false, false) => (Some(self.image.try_clone()?), Some(self.image)),
            (false, true) => (Some(self.image), None),
            (true, false) => (None, Some(self.image)),
            (true, true) => unreachable!(),
        };
        Ok((
            image_incl.map(|image| SubsetGenItem {
                lines: lines_incl,
                image,
                dirty_lines: self.dirty_lines.clone(),
                dirty: self.dirty,
            }),
            image_excl.map(|image| SubsetGenItem {
                lines: lines_excl,
                image,
                dirty_lines: self.dirty_lines,
                dirty: self.dirty,
            }),
        ))
    }

    fn try_clone(&self) -> Result<SubsetGenItem> {
        Ok(SubsetGenItem {
            lines: self.lines.clone(),
            image: self.image.try_clone()?,
            dirty_lines: self.dirty_lines.clone(),
            dirty: self.dirty,
        })
    }
}

impl SubsetGen {
    fn new(
        mode: SubsetGenMode,
        subset_lines: Vec<HashSet<usize>>,
        image: MemoryImageMmap,
        dirty_lines: HashSet<usize>,
    ) -> SubsetGen {
        SubsetGen {
            groups: vec![SubsetGenItem {
                lines: subset_lines,
                image,
                dirty_lines,
                dirty: false,
            }],
            mode,
        }
    }

    fn new_empty(mode: SubsetGenMode) -> SubsetGen {
        SubsetGen {
            groups: Vec::new(),
            mode,
        }
    }

    /// Apply a store to all groups that include its line.
    fn apply_store(&mut self, store: &dyn Store, last: bool) -> Result<()> {
        let line_number = store.line_number();
        let mut new_groups = Vec::with_capacity(self.groups.len() * 2);
        for group in self.groups.drain(..) {
            // Partition in groups that have this line and groups that don't. For eADR, apply store to all groups.
            let (group_incl, group_excl) = if self.mode == SubsetGenMode::PersistentCache {
                (Some(group), None)
            } else {
                group.partition(line_number)?
            };
            if let Some(mut g) = group_incl {
                store.apply_to(&mut g.image);
                if last {
                    g.dirty_lines.remove(&line_number);
                } else {
                    // Make sure that a line that is not last is included (for partial NT stores).
                    g.dirty_lines.insert(line_number);
                }
                g.dirty = true;
                new_groups.push(g);
            }
            if let Some(g) = group_excl {
                new_groups.push(g);
            }
        }
        self.groups = new_groups;
        Ok(())
    }

    /// Read the latest contents of the given cache line.
    fn read_latest_line(&self, line_number: usize) -> [u8; 64] {
        // Find a group that includes the line number, or use the first group.
        let group = self
            .groups
            .iter()
            .find(|group| group.lines.iter().any(|lines| lines.contains(&line_number)))
            .unwrap_or_else(|| self.groups.first().unwrap());
        let start = line_number * CACHELINE_SIZE;
        let end = start + CACHELINE_SIZE;
        group.image[start..end].try_into().unwrap()
    }

    fn yield_images(
        &mut self,
        write_limit: Option<usize>,
        include_nt: IncludeNT,
        mut yield_image: impl FnMut(&MemoryImageMmap, Vec<PMCrashPersistenceType>) -> Result<()>,
    ) -> Result<()> {
        for group in self.groups.iter_mut().filter(|g| g.dirty) {
            group.dirty = false;
            if group.dirty_lines.is_empty() {
                // Looks like we ended up with a fully persisted image, which was already generated before.
                continue;
            }
            group.image.memoize_hash();
            yield_image(
                &group.image,
                if self.mode == SubsetGenMode::PersistentCache {
                    vec![PMCrashPersistenceType::StrictSubsetPersisted {
                        persisted_lines: None,
                        write_limit,
                        include_nt: include_nt.clone(),
                        dirty_lines: group.dirty_lines.iter().copied().collect(),
                    }]
                } else {
                    group
                        .lines
                        .iter()
                        .map(|lines| PMCrashPersistenceType::StrictSubsetPersisted {
                            persisted_lines: Some(lines.iter().copied().collect()),
                            write_limit,
                            include_nt: include_nt.clone(),
                            dirty_lines: group.dirty_lines.iter().copied().collect(),
                        })
                        .collect()
                },
            )?;
        }
        Ok(())
    }

    /// Perform a lazy clone that does CoW.
    fn lazy_clone(&self) -> SubsetGenClone<'_> {
        SubsetGenClone {
            orig: self,
            modified: SubsetGen::new_empty(self.mode),
            modified_lines: HashSet::new(),
            cloned_idx: HashSet::new(),
        }
    }

    /// Create a clone that only includes groups with the given lines.
    fn with_groups(&self, subset_lines: Vec<HashSet<usize>>) -> Result<SubsetGen> {
        let mut new_groups = Vec::new();
        for group in &self.groups {
            let filtered = group
                .lines
                .iter()
                .filter(|&l1| subset_lines.iter().any(|l2| l1 == l2))
                .cloned()
                .collect_vec();
            if !filtered.is_empty() {
                let mut new_group = group.try_clone()?;
                new_group.lines = filtered;
                new_groups.push(new_group);
            }
        }
        Ok(SubsetGen {
            groups: new_groups,
            mode: self.mode,
        })
    }
}

impl<'a> SubsetGenClone<'a> {
    fn set_mode(&mut self, mode: SubsetGenMode) {
        self.modified.mode = mode;
    }

    /// Apply a store to all groups that include its line.
    fn apply_store(&mut self, store: &dyn Store, last: bool) -> Result<()> {
        assert!(self.modified.mode != SubsetGenMode::PersistentCache);
        let line_number = store.line_number();
        // Did we already clone groups with this line?
        if !self.modified_lines.contains(&line_number) {
            for (i, group) in self.orig.groups.iter().enumerate() {
                if !self.cloned_idx.contains(&i)
                    && group.lines.iter().any(|l| l.contains(&line_number))
                {
                    self.modified.groups.push(group.try_clone()?);
                    self.cloned_idx.insert(i);
                }
            }
            self.modified_lines.insert(line_number);
        }
        self.modified.apply_store(store, last)?;
        Ok(())
    }

    fn yield_images(
        &mut self,
        write_limit: Option<usize>,
        include_nt: IncludeNT,
        mut yield_image: impl FnMut(&MemoryImageMmap, Vec<PMCrashPersistenceType>) -> Result<()>,
    ) -> Result<()> {
        self.modified
            .yield_images(write_limit, include_nt, &mut yield_image)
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
