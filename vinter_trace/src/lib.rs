use anyhow::{bail, Context, Result};
use crossbeam_channel::select;
use iced_x86::Mnemonic;
use lazy_static::lazy_static;
use panda::prelude::*;
use panda::regs::Reg as PandaReg;
use panda::Callback;
use std::fs::File;
use std::ptr::addr_of_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use vinter_common::trace::{new_trace_writer_bin, Metadata, PmemTraceEntry, TraceEntry};

mod disasm;
use disasm::disassemble_at;

mod pipe;
pub mod tracer;
pub mod vm;

lazy_static! {
    static ref ARGS: Args = Args::from_panda_args();
}

#[derive(PandaArgs)]
#[name = "vinter_trace"]
struct Args {
    #[arg(default = "vinter_trace.bin", about = "File to log trace results")]
    out_trace_file: String,

    #[arg(about = "Verbose print")]
    debug: bool,

    #[arg(about = "Physical address where PMEM starts")]
    pmem_start: u64,

    #[arg(about = "Length of PMEM area")]
    pmem_len: u64,

    #[arg(
        default = "all",
        about = "What to trace. Comma-separated list of: read, write, hypercall, fence, flush"
    )]
    trace: String,

    #[arg(
        default = "none",
        about = "What metadata to record. Comma-separated list of: kernel_stacktrace"
    )]
    metadata: String,

    #[arg(
        default = "all",
        about = "After which entry to begin the trace file. One of: read, write, hypercall, fence, flush, any"
    )]
    beginning: String,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            out_trace_file: "vinter_trace.bin".to_string(),
            debug: false,
            pmem_start: 0,
            pmem_len: 0,
            trace: "all".to_string(),
            metadata: "none".to_string(),
            beginning: "any".to_string(),
        }
    }
}

/// State to keep between init and uninit
static mut TRACER_STATE: Option<TracerState> = None;

#[panda::init]
fn panda_init(_: &mut PluginHandle) -> bool {
    lazy_static::initialize(&ARGS);
    match init() {
        Ok(state) => {
            unsafe {
                TRACER_STATE = Some(state);
            }
            true
        }
        Err(err) => {
            eprintln!("{}", err);
            false
        }
    }
}

#[panda::uninit]
fn panda_uninit(_: &mut PluginHandle) {
    let state = unsafe { std::mem::take(&mut *addr_of_mut!(TRACER_STATE)) };
    uninit(state.unwrap()).expect("uninit failed");
}

const CPUID_HYPERCALL_MAGIC: u64 = 0x40000000; // see hypercall.c
const CPUID_VINTER_SUCCESS_MAGIC: u64 = 0x50000000; // see hypercall.c

// from std::ptr::copy documentation
/// # Safety
///
/// * `ptr` must be correctly aligned for its type and non-zero.
/// * `ptr` must be valid for reads of `elts` contiguous elements of type `T`.
/// * Those elements must not be used after calling this function unless `T: Copy`.
unsafe fn from_buf_raw<T>(ptr: *const T, elts: usize) -> Vec<T> {
    let mut dst = Vec::with_capacity(elts);

    // SAFETY: Our precondition ensures the source is aligned and valid,
    // and `Vec::with_capacity` ensures that we have usable space to write them.
    std::ptr::copy(ptr, dst.as_mut_ptr(), elts);

    // SAFETY: We created it with this much capacity earlier,
    // and the previous `copy` has initialized these elements.
    dst.set_len(elts);
    dst
}

/// What to trace, for selective tracing.
#[derive(Debug, Clone, Copy)]
struct TraceWhat {
    read: bool,
    write: bool,
    flush: bool,
    fence: bool,
    hypercall: bool,
}

impl TraceWhat {
    pub fn all() -> TraceWhat {
        TraceWhat {
            read: true,
            write: true,
            flush: true,
            fence: true,
            hypercall: true,
        }
    }

    pub fn none() -> TraceWhat {
        TraceWhat {
            read: false,
            write: false,
            flush: false,
            fence: false,
            hypercall: false,
        }
    }

    pub fn enable(&mut self, s: &str) -> Result<()> {
        match s {
            "read" => self.read = true,
            "write" => self.write = true,
            "flush" => self.flush = true,
            "fence" => self.fence = true,
            "hypercall" => self.hypercall = true,
            s => bail!("unknown trace option {}", s),
        }
        Ok(())
    }

    pub fn is_enabled(self, s: &str) -> Result<bool> {
        match s {
            "read" => return Ok(self.read),
            "write" => return Ok(self.write),
            "flush" => return Ok(self.flush),
            "fence" => return Ok(self.fence),
            "hypercall" => return Ok(self.hypercall),
            s => bail!("unknown trace option {}", s),
        }
    }
}

/// What to record as metadata.
#[derive(Debug, Clone, Copy)]
struct MetadataWhat {
    /// Record a kernel stacktrace, based on a frame pointer walk.
    kernel_stacktrace: bool,
}

impl MetadataWhat {
    pub fn all() -> MetadataWhat {
        MetadataWhat {
            kernel_stacktrace: true,
        }
    }

    pub fn none() -> MetadataWhat {
        MetadataWhat {
            kernel_stacktrace: false,
        }
    }

    pub fn enable(&mut self, s: &str) -> Result<()> {
        match s {
            "kernel_stacktrace" => self.kernel_stacktrace = true,
            s => bail!("unknown metadata option {}", s),
        }
        Ok(())
    }
}

/// What to trace, for selective tracing.
#[derive(Debug, Clone, Copy)]
struct BeginWhere {
    all: bool,
    read: bool,
    write: bool,
    flush: bool,
    fence: bool,
    hypercall: bool,
    trace_rw: bool,
    trace_ff: bool,
}

/// When to start recording a trace
impl BeginWhere {
    pub fn all(trace_rw: bool, trace_ff: bool) -> BeginWhere {
        BeginWhere {
            all: true,
            read: true,
            write: true,
            flush: true,
            fence: true,
            hypercall: true,
            trace_rw,
            trace_ff,
        }
    }

    fn enable_all(&mut self) {
        start_panda_trace(self.trace_rw, self.trace_ff);
        self.all = true;
    }

    pub fn none(trace_rw: bool, trace_ff: bool) -> BeginWhere {
        BeginWhere {
            all: false,
            read: false,
            write: false,
            flush: false,
            fence: false,
            hypercall: false,
            trace_rw,
            trace_ff,
        }
    }

    pub fn enable(&mut self, s: &str) -> Result<()> {
        match s {
            "all" => self.enable_all(),
            "read" => self.read = true,
            "write" => self.write = true,
            "flush" => self.flush = true,
            "fence" => self.fence = true,
            "hypercall" => self.hypercall = true,
            s => bail!("unknown trace option {}", s),
        }
        Ok(())
    }

    pub fn should_trace(&mut self, trace_entry: &TraceEntry) -> bool {
        if self.all {
            return true;
        }

        match trace_entry {
            TraceEntry::Hypercall { .. } => {
                if self.hypercall {
                    self.enable_all();
                }
                self.hypercall
            }
            TraceEntry::Pmem { event, .. } => match event {
                PmemTraceEntry::Read { .. } => {
                    if self.read {
                        self.enable_all();
                    }
                    self.read
                }
                PmemTraceEntry::Write { .. } => {
                    if self.write {
                        self.enable_all();
                    }
                    self.write
                }
                PmemTraceEntry::Clflush { .. }
                | PmemTraceEntry::Clflushopt { .. }
                | PmemTraceEntry::Clwb { .. }
                | PmemTraceEntry::Wbinvd { .. } => {
                    if self.flush {
                        self.enable_all();
                    }
                    self.flush
                }
                PmemTraceEntry::Fence { .. } => {
                    if self.fence {
                        self.enable_all();
                    }
                    self.fence
                }
            },
            TraceEntry::Nvme { event, .. } => {
                println!("nvme Event not implemented to trace: {:?}", event);
                false
            }
        }
    }
}

/// Maximum length of a metadata stacktrace.
const MAX_STACKTRACE_LEN: usize = 20;

/// Collect metadata about the current CPU state.
fn metadata(cpu: &mut CPUState, what: MetadataWhat) -> Metadata {
    let mut m = Metadata {
        pc: cpu.panda_guest_pc,
        in_kernel: panda::in_kernel_mode(cpu),
        ..Default::default()
    };
    if what.kernel_stacktrace && m.in_kernel {
        let mut st = Vec::new();
        let mut fp = panda::regs::get_reg(cpu, PandaReg::RBP);
        let mut buf = [0u8; 16];
        // fp with LSB set is not a frame pointer, see ENCODE_FRAME_POINTER in Linux.
        while fp != 0 && fp & 1 == 0 && st.len() < MAX_STACKTRACE_LEN {
            if panda::mem::virtual_memory_read_into(cpu, fp, &mut buf).is_err() {
                break;
            }
            fp = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            st.push(u64::from_le_bytes(buf[8..16].try_into().unwrap()));
        }
        m.kernel_stacktrace = st;
    }
    m
}

struct TracerState {
    writer_thread: thread::JoinHandle<()>,
    done_send: crossbeam_channel::Sender<()>,
}

fn init() -> Result<TracerState> {
    let mut trace_out = new_trace_writer_bin(
        File::create(&ARGS.out_trace_file).context("could not open out_trace_file")?,
    );
    let (trace_send, trace_recv) = crossbeam_channel::unbounded::<TraceEntry>();
    let (done_send, done_recv) = crossbeam_channel::bounded(0);

    let id = Arc::new(AtomicUsize::new(0));
    // We only need to record fences if there are any new writes or flushes.
    let have_writes = Arc::new(AtomicBool::new(false));

    let trace_enabled = if ARGS.trace == "all" {
        TraceWhat::all()
    } else {
        let mut tw = TraceWhat::none();
        for s in ARGS.trace.split(',') {
            tw.enable(s)?;
        }
        tw
    };

    let metadata_what = match ARGS.metadata.as_ref() {
        "all" => MetadataWhat::all(),
        "none" => MetadataWhat::none(),
        list => {
            let mut mw = MetadataWhat::none();
            for s in list.split(',') {
                mw.enable(s)?;
            }
            mw
        }
    };

    let trace_rw = trace_enabled.read || trace_enabled.write;
    let trace_ff = trace_enabled.fence || trace_enabled.flush;

    let mut begin_trace = if ARGS.beginning == "any" {
        start_panda_trace(trace_rw, trace_ff);
        BeginWhere::all(trace_rw, trace_ff)
    } else {
        let mut bw = BeginWhere::none(trace_rw, trace_ff);
        if trace_enabled.is_enabled(ARGS.beginning.as_str())? {
            bw.enable(ARGS.beginning.as_str())?;
        } else {
            bail!("beginning option {} is not traced.", ARGS.beginning);
        }
        bw
    };

    let writer_thread = std::thread::spawn(move || loop {
        select! {
            recv(trace_recv) -> entry => {
                let trace_entry = entry.unwrap();
                if !begin_trace.should_trace(&trace_entry) {
                    continue;
                }
                trace_entry
                    .encode_into_std_write(&mut trace_out)
                    .expect("failed writing trace");
            }
            recv(done_recv) -> _ => {
                break;
            }
        }
    });

    if trace_enabled.read {
        let trace_send = trace_send.clone();
        let id = id.clone();
        Callback::new().phys_mem_after_read(
            move |_cpu_state: &mut CPUState,
                  _pc: target_ptr_t,
                  addr: target_ptr_t,
                  size: usize,
                  buf: *mut u8| {
                if addr < ARGS.pmem_start || addr >= ARGS.pmem_start + ARGS.pmem_len {
                    return;
                }
                trace_send
                    .send(TraceEntry::Pmem {
                        id: id.fetch_add(1, Ordering::Relaxed),
                        event: PmemTraceEntry::Read {
                            address: (addr - ARGS.pmem_start).try_into().unwrap(),
                            size,
                            content: unsafe { from_buf_raw(buf, size) },
                        },
                    })
                    .expect("failed writing trace");
            },
        );
    }

    if trace_enabled.write {
        let trace_send = trace_send.clone();
        let id = id.clone();
        let have_writes = have_writes.clone();
        Callback::new().phys_mem_after_write(
            move |cpu_state: &mut CPUState,
                  pc: target_ptr_t,
                  addr: target_ptr_t,
                  size: usize,
                  buf: *mut u8| {
                if addr < ARGS.pmem_start || addr >= ARGS.pmem_start + ARGS.pmem_len {
                    return;
                }
                have_writes.store(true, Ordering::Relaxed);

                let insn = match disassemble_at(cpu_state, pc) {
                    Ok(insn) => insn,
                    Err(err) => {
                        eprintln!("could not disassemble instruction at 0x{:x}: {}", pc, err);
                        return;
                    }
                };

                trace_send
                    .send(TraceEntry::Pmem {
                        id: id.fetch_add(1, Ordering::Relaxed),
                        event: PmemTraceEntry::Write {
                            address: (addr - ARGS.pmem_start).try_into().unwrap(),
                            size,
                            content: unsafe { from_buf_raw(buf, size) },
                            non_temporal: insn.is_nt(),
                            metadata: metadata(cpu_state, metadata_what),
                        },
                    })
                    .expect("failed writing trace");
            },
        );
    }

    if trace_enabled.fence || trace_enabled.flush {
        Callback::new().insn_translate(move |cpu_state: &mut CPUState, pc: target_ptr_t| {
            let insn = match disassemble_at(cpu_state, pc) {
                Ok(insn) => insn,
                Err(err) => {
                    eprintln!("could not disassemble instruction at 0x{:x}: {}", pc, err);
                    return false;
                }
            };

            insn.is_fence() && trace_enabled.fence || insn.is_flush() && trace_enabled.flush
        });
    }

    if trace_enabled.fence || trace_enabled.flush {
        let trace_send = trace_send.clone();
        let id = id.clone();
        Callback::new().insn_exec(move |cpu_state: &mut CPUState, pc: target_ptr_t| {
            let insn = match disassemble_at(cpu_state, pc) {
                Ok(insn) => insn,
                Err(err) => {
                    eprintln!("could not disassemble instruction at 0x{:x}: {}", pc, err);
                    return;
                }
            };

            let mnemonic = format!("{:?}", insn.instr.mnemonic()).to_lowercase();

            if insn.is_fence() {
                if have_writes
                    .compare_exchange(true, false, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    trace_send
                        .send(TraceEntry::Pmem {
                            id: id.fetch_add(1, Ordering::Relaxed),
                            event: PmemTraceEntry::Fence {
                                mnemonic,
                                metadata: metadata(cpu_state, metadata_what),
                            },
                        })
                        .expect("failed writing trace");
                }
            } else if insn.is_flush() {
                have_writes.store(true, Ordering::Relaxed);
                // Record the physical address for cache flushes.
                let address: Option<u64> = if insn.need_va() {
                    if let Some(virtual_addr) = insn.va(cpu_state) {
                        match panda::mem::virt_to_phys(cpu_state, virtual_addr) {
                            Some(physical_addr) => {
                                if physical_addr >= ARGS.pmem_start
                                    && physical_addr < ARGS.pmem_start + ARGS.pmem_len
                                {
                                    Some((physical_addr - ARGS.pmem_start).try_into().unwrap())
                                } else {
                                    // Don't trace flushes outside of the PMEM area.
                                    return;
                                }
                            }
                            None => {
                                eprintln!(
                                    "could not translate memory operand at 0x{:x}: {:?}",
                                    pc,
                                    insn.instr.mnemonic()
                                );
                                return;
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                trace_send
                    .send(TraceEntry::Pmem {
                        id: id.fetch_add(1, Ordering::Relaxed),
                        event: match insn.instr.mnemonic() {
                            Mnemonic::Clflush => PmemTraceEntry::Clflush {
                                address: address.unwrap_or(0),
                                mnemonic,
                                metadata: metadata(cpu_state, metadata_what),
                            },
                            Mnemonic::Clflushopt => PmemTraceEntry::Clflushopt {
                                address: address.unwrap_or(0),
                                mnemonic,
                                metadata: metadata(cpu_state, metadata_what),
                            },
                            Mnemonic::Clwb => PmemTraceEntry::Clwb {
                                address: address.unwrap_or(0),
                                mnemonic,
                                metadata: metadata(cpu_state, metadata_what),
                            },
                            Mnemonic::Wbinvd => PmemTraceEntry::Wbinvd { mnemonic }, // wbinvd does not have an address, assume everything else works
                            _ => unreachable!(),
                        },
                    })
                    .expect("failed writing trace");
            }
        });
    }

    if trace_enabled.hypercall {
        let trace_send = trace_send.clone();
        Callback::new().guest_hypercall(move |cpu_state: &mut CPUState| {
            let rax = panda::regs::get_reg(cpu_state, PandaReg::RAX);
            if rax & 0xFFFFFFFF != CPUID_HYPERCALL_MAGIC {
                return false;
            }

            let rbx = panda::regs::get_reg(cpu_state, PandaReg::RBX);
            let rcx = panda::regs::get_reg(cpu_state, PandaReg::RCX);
            let action = cpu_state.mem_read_string(rbx);
            let valuestring = cpu_state.mem_read_string(rcx);
            let value = if valuestring.parse::<u8>().is_ok() {
                valuestring
                    .parse()
                    .context("invalid hypercall value")
                    .unwrap()
            } else {
                0
            };
            trace_send
                .send(TraceEntry::Hypercall {
                    id: id.fetch_add(1, Ordering::Relaxed),
                    action,
                    value,
                })
                .expect("failed writing trace");
            // return value
            panda::regs::set_reg(cpu_state, PandaReg::RAX, CPUID_VINTER_SUCCESS_MAGIC);
            // prevent further processing of cpuid
            true
        });
    }

    Ok(TracerState {
        writer_thread,
        done_send,
    })
}

fn start_panda_trace(trace_rw: bool, trace_ff: bool) {
    unsafe {
        panda::sys::panda_do_flush_tb();
        if trace_rw {
            panda::sys::panda_enable_memcb();
        }
        if trace_rw || trace_ff {
            panda::sys::panda_enable_precise_pc();
        }
    }
}

fn uninit(state: TracerState) -> Result<()> {
    state.done_send.send(())?;
    state
        .writer_thread
        .join()
        .expect("could not join writer thread");
    Ok(())
}

/// configuration for a single tracing operation
#[derive(Clone)]
pub struct WorkDir {
    dir: String,
}

impl WorkDir {
    pub fn new(work_dir: &String) -> Self {
        Self {
            dir: format!("{}", work_dir),
        }
    }

    pub fn work_dir(&self) -> String {
        self.dir.clone()
    }

    pub fn pipe_path(&self) -> String {
        format!("{}/pipe", self.dir)
    }

    pub fn trace_path(&self) -> String {
        format!("{}/trace.bin", self.dir)
    }

    pub fn pmem_image_path(&self) -> String {
        format!("{}/pmem.raw", self.dir)
    }

    pub fn nvme_image_path(&self) -> String {
        format!("{}/nvme.raw", self.dir)
    }

    pub fn pmem_base_image_path(&self) -> String {
        format!("{}/pmem_base.raw", self.dir)
    }

    pub fn nvme_base_image_path(&self) -> String {
        format!("{}/nvme_base.raw", self.dir)
    }

    pub fn panda_final_img_path(&self) -> String {
        format!("{}/panda_final.img", self.dir)
    }

    pub fn log_path(&self) -> String {
        format!("{}/log", self.dir)
    }

    pub fn io_log_path(&self) -> String {
        format!("{}/io_log", self.dir)
    }
}
