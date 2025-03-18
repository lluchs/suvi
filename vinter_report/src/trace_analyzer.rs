use std::collections::HashSet;
use std::fmt::Write;
use std::io::Write as IOWrite;
use std::{collections::HashMap, fs::File, io::BufReader, path::PathBuf, time::Instant};

use anyhow::{bail, Context, Result};
use colored::Colorize;
use vinter_common::trace::PmemTraceEntry;
use vinter_common::{
    fptree::FailurePointTree,
    trace::{self, TraceEntry},
    Bug,
};
use vinter_common::{BugType, FPTBug};

use crate::stacktrace::init_addr2line;
use crate::CACHELINE_SIZE;

pub struct TraceFilter {
    pub read: bool,
    pub write: bool,
    pub fence: bool,
    pub clflush: bool,
    pub clflushopt: bool,
    pub clwb: bool,
    pub wbinvd: bool,
    pub hypercall: bool,
}

impl TraceFilter {
    pub fn new(initial_value: bool) -> TraceFilter {
        TraceFilter {
            read: initial_value,
            write: initial_value,
            fence: initial_value,
            clflush: initial_value,
            clflushopt: initial_value,
            clwb: initial_value,
            wbinvd: initial_value,
            hypercall: initial_value,
        }
    }
    pub fn set_all(&mut self, new_value: bool) {
        self.read = new_value;
        self.write = new_value;
        self.fence = new_value;
        self.clflush = new_value;
        self.clflushopt = new_value;
        self.clwb = new_value;
        self.wbinvd = new_value;
        self.hypercall = new_value;
    }
}

#[derive(PartialEq, Clone)]
enum StoreState {
    Modified,
    PartiallyFlushed,
    Flushed,
    // Fenced, // Unused, but included in the Mumak design
}

#[derive(Clone)]
struct Store {
    size: usize,
    instruction_id: usize,
    state: StoreState,
    checkpoint_id: isize,
    kernel_stacktrace: Vec<u64>,
}

impl Store {
    fn new(
        size: usize,
        instruction_id: usize,
        checkpoint_id: isize,
        kernel_stacktrace: Vec<u64>,
    ) -> Store {
        Store {
            size,
            instruction_id,
            state: StoreState::Modified,
            checkpoint_id,
            kernel_stacktrace,
        }
    }
    fn change_state(&mut self, new_state: StoreState) {
        self.state = new_state;
    }
}

fn print_trace_line(id: usize, action: &str, address: Option<usize>, arg: Option<&str>) {
    print!("{} {}", format!("{:>10}", id).white(), action.yellow());
    if let Some(address) = address {
        print!(" {}", format!("0x{:x}", address).blue());
    }
    if let Some(arg) = arg {
        print!(" {}", arg);
    }
    print!("\n");
}

fn print_content(content: &[u8]) {
    let cfg = pretty_hex::HexConfig {
        title: false,
        ascii: true,
        width: 0,
        group: 0,
        chunk: 1,
        ..Default::default()
    };
    println!("{:11}{}", "", pretty_hex::config_hex(&content, cfg));
}

macro_rules! get_kernel_stacktrace {
    ($metadata:expr; $a2l:expr; $output:expr; $padding:expr) => {
        if let Some(a2l) = &$a2l {
            if $metadata.in_kernel {
                write!(
                    $output,
                    "{:width$}{} {}",
                    "",
                    "pc:".bright_black(),
                    $crate::stacktrace::print_frame(a2l, $metadata.pc),
                    width = $padding,
                )
                .unwrap();
                if !$metadata.kernel_stacktrace.is_empty() {
                    for (i, addr) in $metadata.kernel_stacktrace.iter().enumerate() {
                        write!(
                            $output,
                            "{:width$}{} {}",
                            "",
                            format!("#{}:", i + 1).bright_black(),
                            $crate::stacktrace::print_frame(a2l, *addr),
                            width = $padding,
                        )
                        .unwrap();
                    }
                }
            }
        }
    };
}

pub struct TraceAnalyzer {
    fences_pending: HashMap<usize, Store>,
    flushes_pending: HashMap<usize, Store>,
    bugs: Vec<Bug>,
    unordered_flushes: Vec<usize>,
    timing_start_trace_analysis: Instant,
    timing_end_trace_analysis: Instant,
    failure_point_tree: FailurePointTree,
    trace_entries: HashMap<usize, TraceEntry>,
}

impl TraceAnalyzer {
    pub fn new() -> TraceAnalyzer {
        let mut failure_point_tree = FailurePointTree::new();
        failure_point_tree.set_trace_analysis(true);
        TraceAnalyzer {
            fences_pending: HashMap::new(),
            flushes_pending: HashMap::new(),
            bugs: Vec::new(),
            unordered_flushes: Vec::new(),
            timing_start_trace_analysis: Instant::now(),
            timing_end_trace_analysis: Instant::now(),
            failure_point_tree,
            trace_entries: HashMap::new(),
        }
    }
    pub fn read_trace(
        &self,
        trace: PathBuf,
        vmlinux: Option<PathBuf>,
        filter: Option<String>,
        lines: Vec<usize>,
        skip: Option<usize>,
        count: Option<usize>,
        show_pmem_entries: bool,
        show_nvme_entries: bool,
    ) -> Result<()> {
        let trace_filter = if let Some(filter) = filter {
            let mut tf = TraceFilter::new(false);

            for entry in filter.split(",") {
                match entry {
                    "all" => {
                        tf.set_all(true);
                        break;
                    }
                    "read" => {
                        tf.read = true;
                    }
                    "write" => {
                        tf.write = true;
                    }
                    "fence" => {
                        tf.fence = true;
                    }
                    "flush" => {
                        tf.clflush = true;
                        tf.clflushopt = true;
                        tf.clwb = true;
                        tf.wbinvd = true;
                    }
                    "clflush" => {
                        tf.clflush = true;
                    }
                    "clflushopt" => {
                        tf.clflushopt = true;
                    }
                    "clwb" => {
                        tf.clwb = true;
                    }
                    "wbinvd" => {
                        tf.wbinvd = true;
                    }
                    "hypercall" => {
                        tf.hypercall = true;
                    }
                    _ => {
                        println!("Unsupported filter: {}", entry);
                        return Ok(());
                    }
                }
            }

            tf
        } else {
            TraceFilter::new(true)
        };

        let a2l = if let Some(vmlinux) = vmlinux {
            Some(init_addr2line(&vmlinux)?)
        } else {
            None
        };
        let mut file = BufReader::new(File::open(&trace).context("could not open trace file")?);

        let filtering_lines = !lines.is_empty();
        let filter_lines: Box<dyn Fn(usize) -> bool> = if lines.is_empty() {
            Box::new(|_: usize| true)
        } else {
            let lines: HashSet<usize> = HashSet::from_iter(lines);
            Box::new(move |addr: usize| lines.contains(&(addr / CACHELINE_SIZE)))
        };

        let mut have_fenced_instr = false;

        let max_count = if let Some(c) = count {
            if c == 0 {
                println!("Invalid parameter: --count 0 will be ignored.");
            }
            c
        } else {
            0
        };
        let mut current_count = 0;

        for entry in trace::parse_trace_file_bin(&mut file).skip(skip.unwrap_or(0)) {
            current_count += 1;
            if max_count > 0 && current_count > max_count {
                return Ok(());
            }

            let entry = entry?;

            match entry.clone() {
                TraceEntry::Hypercall {
                    id, action, value, ..
                } => {
                    if trace_filter.hypercall {
                        print_trace_line(
                            id,
                            "Hypercall",
                            None,
                            Some(&format!("{} {}", action, value)),
                        );
                    }
                }
                TraceEntry::Pmem { id, event } => {
                    if show_pmem_entries {
                        match event.clone() {
                            PmemTraceEntry::Write {
                                address,
                                metadata,
                                size,
                                content,
                                non_temporal,
                                ..
                            } => {
                                let usizeaddress = address.try_into().unwrap();
                                if trace_filter.write && filter_lines(usizeaddress) {
                                    print_trace_line(
                                        id,
                                        if non_temporal { "NT-Write" } else { "Write " },
                                        Some(usizeaddress),
                                        Some(&format!("size {}", size)),
                                    );
                                    print_content(&content);

                                    let mut stacktrace = String::new();
                                    get_kernel_stacktrace!(metadata; a2l; stacktrace; 11);
                                    print!("{}", stacktrace);

                                    have_fenced_instr = true;
                                }
                            }
                            PmemTraceEntry::Fence {
                                mnemonic, metadata, ..
                            } => {
                                if trace_filter.fence && (!filtering_lines || have_fenced_instr) {
                                    print_trace_line(id, "Fence", None, Some(&mnemonic));

                                    let mut stacktrace = String::new();
                                    get_kernel_stacktrace!(metadata; a2l; stacktrace; 11);
                                    print!("{}", stacktrace);

                                    have_fenced_instr = false;
                                }
                            }
                            PmemTraceEntry::Clflush {
                                mnemonic,
                                address,
                                metadata,
                            } => {
                                let usizeaddress = address.try_into().unwrap();
                                if trace_filter.clflush && filter_lines(usizeaddress) {
                                    print_trace_line(
                                        id,
                                        "Flush (Clflush)",
                                        Some(usizeaddress),
                                        Some(&mnemonic),
                                    );

                                    let mut stacktrace = String::new();
                                    get_kernel_stacktrace!(metadata; a2l; stacktrace; 11);
                                    print!("{}", stacktrace);

                                    have_fenced_instr = true;
                                }
                            }
                            PmemTraceEntry::Clflushopt {
                                mnemonic,
                                address,
                                metadata,
                            } => {
                                let usizeaddress = address.try_into().unwrap();
                                if trace_filter.clflushopt && filter_lines(usizeaddress) {
                                    print_trace_line(
                                        id,
                                        "Flush (Clflushopt)",
                                        Some(usizeaddress),
                                        Some(&mnemonic),
                                    );

                                    let mut stacktrace = String::new();
                                    get_kernel_stacktrace!(metadata; a2l; stacktrace; 11);
                                    print!("{}", stacktrace);

                                    have_fenced_instr = true;
                                }
                            }
                            PmemTraceEntry::Clwb {
                                mnemonic,
                                address,
                                metadata,
                            } => {
                                let usizeaddress = address.try_into().unwrap();
                                if trace_filter.clwb && filter_lines(usizeaddress) {
                                    print_trace_line(
                                        id,
                                        "Flush (Clwb)",
                                        Some(usizeaddress),
                                        Some(&mnemonic),
                                    );

                                    let mut stacktrace = String::new();
                                    get_kernel_stacktrace!(metadata; a2l; stacktrace; 11);
                                    print!("{}", stacktrace);

                                    have_fenced_instr = true;
                                }
                            }
                            PmemTraceEntry::Wbinvd { mnemonic } => {
                                if trace_filter.wbinvd {
                                    print_trace_line(id, "Flush (Wbinvd)", None, Some(&mnemonic));
                                }
                            }
                            PmemTraceEntry::Read {
                                address,
                                size,
                                content,
                                ..
                            } => {
                                let usizeaddress = address.try_into().unwrap();
                                if trace_filter.read && filter_lines(usizeaddress) {
                                    print_trace_line(
                                        id,
                                        "Read",
                                        Some(usizeaddress),
                                        Some(&format!("size {}", size)),
                                    );
                                    print_content(&content);
                                }
                            }
                        }
                    }
                }
                TraceEntry::Nvme { event, id } => {
                    if show_nvme_entries {
                        match event.clone() {
                            trace::NvmeTraceEntry::Read { offset, length } => {
                                let usizeaddress = offset.try_into().unwrap();
                                if trace_filter.read {
                                    print_trace_line(
                                        id,
                                        "NvmeRead",
                                        Some(usizeaddress),
                                        Some(&format!("size {}", length)),
                                    );
                                }
                            }
                            trace::NvmeTraceEntry::Write {
                                offset,
                                length,
                                data,
                            } => {
                                let usizeaddress = offset.try_into().unwrap();
                                if trace_filter.write {
                                    print_trace_line(
                                        id,
                                        "NvmeWrite",
                                        Some(usizeaddress),
                                        Some(&format!("size {}", length)),
                                    );
                                    print_content(&data);
                                }
                            }
                            trace::NvmeTraceEntry::Flush => {
                                if trace_filter.clflush
                                    || trace_filter.clflushopt
                                    || trace_filter.clwb
                                {
                                    print_trace_line(id, "NvmeFlush", None, None);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn target_store_contains_source_store(
        source_addr: usize,
        source_size: usize,
        target_addr: usize,
        target_size: usize,
    ) -> bool {
        (target_addr <= source_addr) && (target_size >= (source_addr + source_size))
    }

    fn source_store_contains_target_store(
        source_addr: usize,
        source_size: usize,
        target_addr: usize,
        target_size: usize,
    ) -> bool {
        (target_addr >= source_addr) && (target_size <= (source_addr + source_size))
    }

    fn store_is_partially_inside_cacheline_in_left(
        flush_addr: usize,
        flush_size: usize,
        store_addr: usize,
        store_size: usize,
    ) -> bool {
        (flush_addr > store_addr)
            && ((store_addr + store_size) > flush_addr)
            && ((flush_addr + flush_size) > (store_addr + store_size))
    }

    fn store_is_partially_inside_cacheline_in_right(
        flush_addr: usize,
        flush_size: usize,
        store_addr: usize,
        store_size: usize,
    ) -> bool {
        (flush_addr < store_addr)
            && ((flush_addr + flush_size) > store_addr)
            && ((flush_addr + flush_size) < (store_addr + store_size))
    }

    fn store_is_partially_inside_cacheline(
        flush_addr: usize,
        flush_size: usize,
        store_addr: usize,
        store_size: usize,
    ) -> bool {
        Self::store_is_partially_inside_cacheline_in_right(
            flush_addr, flush_size, store_addr, store_size,
        ) || Self::store_is_partially_inside_cacheline_in_left(
            flush_addr, flush_size, store_addr, store_size,
        )
    }

    fn store_is_inside_cacheline(
        flush_addr: usize,
        flush_size: usize,
        store_addr: usize,
        store_size: usize,
    ) -> bool {
        (store_addr >= flush_addr) && (store_addr + store_size <= flush_addr + flush_size)
    }

    pub fn analyze_trace(
        &mut self,
        trace_file: PathBuf,
        vmlinux: Option<PathBuf>,
        output_dir: Option<PathBuf>,
        verbose: bool,
    ) -> Result<(usize, usize)> {
        self.timing_start_trace_analysis = Instant::now();

        let mut ta_entries = 0;
        let mut pre_failure_success = false;
        let mut last_hypercall_checkpoint: isize = -1;
        let mut previous_checkpoints = Vec::new();

        let mut file =
            BufReader::new(File::open(&trace_file).context("could not open trace file")?);

        for entry in trace::parse_trace_file_bin(&mut file) {
            let entry = entry?;
            match entry.clone() {
                TraceEntry::Hypercall {
                    id, action, value, ..
                } => match action.as_ref() {
                    "checkpoint" => {
                        if !pre_failure_success {
                            last_hypercall_checkpoint = isize::from(value);
                            if previous_checkpoints.contains(&last_hypercall_checkpoint) {
                                bail!(
                                    "duplicate checkpoint id {} at trace_id {}",
                                    last_hypercall_checkpoint,
                                    id
                                );
                            } else {
                                previous_checkpoints.push(last_hypercall_checkpoint);
                            }
                        }
                    }
                    "success" => {
                        if pre_failure_success {
                            bail!("multiple success hypercalls");
                        }
                        pre_failure_success = true;
                    }
                    _ => {}
                },

                TraceEntry::Pmem { id, event } => match event.clone() {
                    PmemTraceEntry::Write {
                        address,
                        size,
                        non_temporal,
                        metadata,
                        ..
                    } => {
                        if last_hypercall_checkpoint >= 0 {
                            ta_entries += 1;
                            if metadata.kernel_stacktrace.is_empty() {
                                bail!("kernel_stacktrace is empty. Please regenerate trace with a kernel_stacktrace included.");
                            }
                            self.trace_entries.insert(id, entry);
                            self.process_trace_entry_write(
                                address.try_into().unwrap(),
                                size,
                                non_temporal,
                                id,
                                last_hypercall_checkpoint,
                                metadata.kernel_stacktrace,
                            );
                        }
                    }
                    PmemTraceEntry::Fence { metadata, .. } => {
                        if last_hypercall_checkpoint >= 0 {
                            ta_entries += 1;
                            if metadata.kernel_stacktrace.is_empty() {
                                bail!("kernel_stacktrace is empty. Please regenerate trace with a kernel_stacktrace included.");
                            }
                            self.trace_entries.insert(id, entry);
                            self.process_trace_entry_fence(
                                id,
                                last_hypercall_checkpoint,
                                metadata.kernel_stacktrace,
                            );
                        }
                    }
                    PmemTraceEntry::Clflush {
                        mnemonic,
                        address,
                        metadata,
                    }
                    | PmemTraceEntry::Clflushopt {
                        mnemonic,
                        address,
                        metadata,
                    }
                    | PmemTraceEntry::Clwb {
                        mnemonic,
                        address,
                        metadata,
                    } => {
                        if last_hypercall_checkpoint >= 0 {
                            ta_entries += 1;
                            if metadata.kernel_stacktrace.is_empty() {
                                bail!("kernel_stacktrace is empty. Please regenerate trace with a kernel_stacktrace included.");
                            }
                            self.trace_entries.insert(id, entry);
                            self.process_trace_entry_flush(
                                &mnemonic,
                                address.try_into().unwrap(),
                                id,
                                last_hypercall_checkpoint,
                                metadata.kernel_stacktrace,
                            );
                        }
                    }
                    PmemTraceEntry::Read { .. } => {}
                    PmemTraceEntry::Wbinvd { .. } => todo!(),
                },
                TraceEntry::Nvme { .. } => {
                    bail!("NVMe event not implemented: {:?}", entry);
                }
            }
        }

        self.check_remainder();

        let a2l = if let Some(vmlinux) = vmlinux {
            Some(init_addr2line(&vmlinux)?)
        } else {
            None
        };

        let mut formatted_output_string = String::new();

        for bug in &self.bugs {
            writeln!(formatted_output_string, "- Bug Type: {:?}", bug.bug_type).unwrap();
            writeln!(formatted_output_string, "  Checkpoint: {}", bug.checkpoint).unwrap();
            writeln!(formatted_output_string, "  Responsible Trace Entries:",).unwrap();
            for entry in &bug.trace_entries {
                match entry {
                    TraceEntry::Pmem { event, .. } => match event {
                        PmemTraceEntry::Write { metadata, .. }
                        | PmemTraceEntry::Fence { metadata, .. } => {
                            if verbose {
                                writeln!(formatted_output_string, "  - {:?}", entry).unwrap();
                            } else {
                                writeln!(formatted_output_string, "  - {:?}", entry.to_id_entry())
                                    .unwrap();
                            }

                            let mut stacktrace = String::new();
                            get_kernel_stacktrace!(metadata; a2l; stacktrace; 6);

                            if !stacktrace.is_empty() {
                                writeln!(formatted_output_string, "    Kernel Symbols:").unwrap();
                                write!(formatted_output_string, "{}", stacktrace).unwrap();
                            }
                        }
                        _ => bail!("Unexpected bug entry."),
                    },
                    TraceEntry::Nvme { .. } => {
                        bail!("NVMe event not implemented: {:?}", entry);
                    }
                    TraceEntry::Hypercall { .. } => {}
                }
            }
            writeln!(formatted_output_string, "").unwrap();
        }

        if let Some(output_dir) = output_dir {
            let mut ta_bugs_file = File::create(output_dir.join("ta_bugs.yaml"))?;
            ta_bugs_file.write_all(formatted_output_string.as_bytes())?;
        } else {
            print!("{}", formatted_output_string);
        }

        self.timing_end_trace_analysis = Instant::now();
        Ok((self.bugs.len(), ta_entries))
    }

    fn process_trace_entry_write(
        &mut self,
        address: usize,
        size: usize,
        non_temporal: bool,
        id: usize,
        checkpoint_id: isize,
        kernel_stacktrace: Vec<u64>,
    ) {
        macro_rules! check_store {
            ($group:expr; $bug_type:expr) => {
                let mut retained_group = $group.clone();
                retained_group.retain(|&k, _| k >= address && k < address + size);

                for (k, v) in retained_group {
                    if Self::target_store_contains_source_store(k, v.size, address, address + size)
                        || Self::source_store_contains_target_store(
                            k,
                            v.size,
                            address.try_into().unwrap(),
                            address + size,
                        )
                    {
                        self.add_bug(
                            $bug_type,
                            Vec::from([v.instruction_id, id]),
                            v.checkpoint_id,
                            v.kernel_stacktrace,
                        );

                        $group.remove(&k);
                    }
                }
            };
        }

        check_store!(self.flushes_pending; BugType::OverwrittenUnflushed);
        check_store!(self.fences_pending; BugType::OverwrittenUnfenced);

        let mut write = Store::new(size, id, checkpoint_id, kernel_stacktrace);

        if non_temporal {
            write.change_state(StoreState::Flushed);
            self.fences_pending.insert(address, write);
        } else {
            self.flushes_pending.insert(address, write);
        }
    }

    fn process_trace_entry_fence(
        &mut self,
        id: usize,
        checkpoint_id: isize,
        kernel_stacktrace: Vec<u64>,
    ) {
        if self.fences_pending.len() == 0 {
            self.add_bug(
                BugType::RedundantFence,
                Vec::from([id]),
                checkpoint_id,
                kernel_stacktrace.clone(),
            );
        }
        self.fences_pending.clear();
        if self.unordered_flushes.len() > 1 {
            self.unordered_flushes.push(id);
            self.add_bug(
                BugType::UnorderedFlushes,
                self.unordered_flushes.clone(),
                checkpoint_id,
                kernel_stacktrace,
            );
        }
        self.unordered_flushes.clear();
    }

    fn process_trace_entry_flush(
        &mut self,
        mnemonic: &String,
        address: usize,
        id: usize,
        checkpoint_id: isize,
        kernel_stacktrace: Vec<u64>,
    ) {
        let mut flushed_stores = 0;
        let flush_end = address + CACHELINE_SIZE;

        let mut retained_group = self.flushes_pending.clone();
        retained_group.retain(|&k, _| k >= address && k < flush_end);
        if retained_group.len() > 0 {
            for (k, mut v) in retained_group {
                if Self::store_is_inside_cacheline(address, CACHELINE_SIZE, k, v.size) {
                    v.change_state(StoreState::Flushed);
                    flushed_stores += 1;
                    self.fences_pending.insert(k, v);
                    self.flushes_pending.remove(&k);
                } else if Self::store_is_partially_inside_cacheline(
                    address,
                    CACHELINE_SIZE,
                    k,
                    v.size,
                ) {
                    if v.state == StoreState::Modified {
                        v.change_state(StoreState::PartiallyFlushed);
                    } else if v.state == StoreState::PartiallyFlushed {
                        self.fences_pending.insert(k, v);
                        self.flushes_pending.remove(&k);
                    }
                    flushed_stores += 1;
                }
            }
        }

        if flushed_stores > 0 {
            match mnemonic.as_ref() {
                "clflushopt" | "clwb" => self.unordered_flushes.push(id),
                _ => (),
            }
        } else {
            self.add_bug(
                BugType::RedundantFlush,
                Vec::from([id]),
                checkpoint_id,
                kernel_stacktrace,
            );
        }
    }

    fn check_remainder(&mut self) {
        for (_, store) in self.flushes_pending.clone() {
            self.add_bug(
                BugType::MissingFlush,
                Vec::from([store.instruction_id]),
                store.checkpoint_id,
                store.kernel_stacktrace,
            );
        }
        for (_, store) in self.fences_pending.clone() {
            self.add_bug(
                BugType::MissingFence,
                Vec::from([store.instruction_id]),
                store.checkpoint_id,
                store.kernel_stacktrace,
            );
        }
        self.fences_pending.clear();
        self.fences_pending.clear();
    }

    // Use the Failure Point tree to deduplicate bugs
    fn add_bug(
        &mut self,
        bug_type: BugType,
        ids: Vec<usize>,
        checkpoint_id: isize,
        kernel_stacktrace: Vec<u64>,
    ) {
        let fpt_bug = FPTBug::new(bug_type.clone(), checkpoint_id);
        let zero_vec = FailurePointTree::get_zero_vec(kernel_stacktrace);
        if self
            .failure_point_tree
            .add_bug(&zero_vec, zero_vec.len(), Some(fpt_bug))
        {
            let mut trace_entries = Vec::new();
            for id in ids {
                trace_entries.push(self.trace_entries.get(&id).unwrap().clone());
            }
            self.bugs
                .push(Bug::new(bug_type, checkpoint_id, trace_entries));
        }
    }

    pub fn get_timing_start_trace_analysis(&self) -> Instant {
        self.timing_start_trace_analysis
    }

    pub fn get_timing_end_trace_analysis(&self) -> Instant {
        self.timing_end_trace_analysis
    }
}
