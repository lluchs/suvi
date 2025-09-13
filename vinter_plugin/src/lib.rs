use core::ffi;
use crossbeam_channel::Sender;
use enumset::EnumSet;
use iced_x86::{Decoder, DecoderOptions, Mnemonic};
use lazy_static::lazy_static;
use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::mem;
use std::sync::{Mutex, RwLock};
use std::thread::JoinHandle;

use vinter_common::trace::{
    new_trace_writer_bin, Metadata, PmemTraceEntry, QEMUBeginWhere, TcgPluginConfig, TraceOption,
};

mod qemu_plugin_bindings;
use qemu_plugin_bindings as qp;

mod writer;
use writer::{writer_main, TraceMessage};

#[no_mangle]
pub static qemu_plugin_version: ffi::c_int = qp::QEMU_PLUGIN_VERSION as ffi::c_int;
#[no_mangle]
pub static vinter_trace_version: ffi::c_int = 1;

//------------------------------------------------------------------------------

#[derive(Debug)]
enum UserdataMem {
    ReadWrite { nt: bool },
    Clflush { disas: String },
    Clflushopt { disas: String },
    Clwb { disas: String },
    StatusHypercall,
    Hypercall,
}

#[derive(Debug)]
enum UserdataExec {
    Wbinvd { disas: String },
    Fence { disas: String },
}

struct WriterThread {
    trace_send: Sender<TraceMessage>,
    done_send: Sender<()>,
    handle: JoinHandle<()>,
}

// save all userdata to make sure the callbacks don't do use-after-free
// use Box here so that the address doesn't change on vector insertion/reallocation
lazy_static! {
    static ref USERDATA_MEM_VEC: Mutex<Vec<Box<UserdataMem>>> = Mutex::new(Vec::new());
    static ref USERDATA_EXEC_VEC: Mutex<Vec<Box<UserdataExec>>> = Mutex::new(Vec::new());
    // static ref HAVE_WRITES: Mutex<bool> = Mutex::new(false);
    static ref HAVE_CHECKPOINT_SIGNAL_INSN: Mutex<bool> = Mutex::new(false);
    static ref HAVE_CHECKPOINT_STATUS_SIGNAL_INSN: Mutex<bool> = Mutex::new(false);
    static ref HAVE_PMEM_INIT: Mutex<bool> = Mutex::new(false);

    static ref WRITER_THREAD: Mutex<Option<WriterThread>> = Mutex::new(None);
    static ref CONFIG: RwLock<TcgPluginConfig> = RwLock::new(TcgPluginConfig::default());
    static ref BEGIN_WHERE: Mutex<QEMUBeginWhere> = Mutex::new(QEMUBeginWhere::default());
}

fn send_msg(msg: TraceMessage) {
    WRITER_THREAD
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .trace_send
        .send(msg)
        .expect("failed send to writer thread");
}

fn should_trace(conf: &TcgPluginConfig, opt: TraceOption) -> bool {
    if conf.trace_what.contains(opt) {
        BEGIN_WHERE.lock().unwrap().should_trace(opt)
    } else {
        false
    }
}

#[no_mangle]
extern "C" fn my_vcpu_insn_exec_cb(_vcpu_index: ffi::c_uint, userdata: *mut ffi::c_void) {
    let u: &UserdataExec = unsafe { &*(userdata as *const UserdataExec) };

    // filtering happens in hook_insn
    match u {
        UserdataExec::Wbinvd { disas } => {
            // *HAVE_WRITES.lock().unwrap() = true;
            send_msg(TraceMessage::Pmem(PmemTraceEntry::Wbinvd {
                mnemonic: disas.to_string(),
            }));
        }
        UserdataExec::Fence { disas } => {
            // let mut have_writes = HAVE_WRITES.lock().unwrap();
            // if *have_writes {
            //     *have_writes = false;
            //     send_msg(TraceMessage::Pmem(PmemTraceEntry::Fence));
            // }
            send_msg(TraceMessage::Pmem(PmemTraceEntry::Fence {
                mnemonic: disas.to_string(),
                metadata: Metadata::default(),
            }));
        }
    }
}

#[no_mangle]
extern "C" fn my_vcpu_mem_cb(
    vcpu_index: ffi::c_uint,
    info: qp::QemuPluginMeminfo,
    vaddr: u64,
    userdata: *mut ffi::c_void,
) {
    let conf = CONFIG.read().unwrap();

    let u: &UserdataMem = unsafe { &*(userdata as *const UserdataMem) };

    // handle checkpoint up here because it doesn't count as a normal memory access
    // otherwise we would skip it as it is not in pmem range
    if let UserdataMem::Hypercall | UserdataMem::StatusHypercall = u {
        let mut value: u8 = 0;
        let mut action = "checkpoint";
        unsafe {
            qp::qemu_plugin_vcpu_memory_rw(
                vcpu_index,
                vaddr,
                &mut value as *mut _ as *mut ffi::c_void,
                1,
                false,
                false,
            )
        };
        if let UserdataMem::StatusHypercall = u {
            match value {
                0 => {
                    action = "start";
                    initialize_pmem_area();
                }
                1 => {
                    action = "success";
                    if conf.save_pmem_to_file {
                        write_pmem_area_to_file();
                    }
                }
                2 => {
                    action = "fail";
                }
                _ => {
                    panic!("unknown status hypercall value: {}", value);
                }
            }
            value = 0;
        }

        if should_trace(&conf, TraceOption::Hypercall) {
            send_msg(TraceMessage::Hypercall {
                action: action.to_string(),
                value,
            });
        }
        return;
    }

    let paddr =
        unsafe { qp::qemu_plugin_hwaddr_phys_addr(qp::qemu_plugin_get_hwaddr(info, vaddr)) };
    if paddr < conf.pmem_start || paddr >= conf.pmem_start + conf.pmem_len {
        return;
    }
    let address = paddr - conf.pmem_start;
    // *HAVE_WRITES.lock().unwrap() = true;

    match u {
        // filtering of checkpoint and flush happens in hook_insn
        UserdataMem::Hypercall => panic!("hypercall handled above"),
        UserdataMem::StatusHypercall => panic!("status hypercall handled above"),
        UserdataMem::Clflush { disas } => {
            // *HAVE_WRITES.lock().unwrap() = true;
            send_msg(TraceMessage::Pmem(PmemTraceEntry::Clflush {
                address: address.try_into().unwrap(),
                mnemonic: disas.to_string(),
                metadata: Metadata::default(),
            }));
        }
        UserdataMem::Clflushopt { disas } => {
            // *HAVE_WRITES.lock().unwrap() = true;
            send_msg(TraceMessage::Pmem(PmemTraceEntry::Clflushopt {
                address: address.try_into().unwrap(),
                mnemonic: disas.to_string(),
                metadata: Metadata::default(),
            }));
        }
        UserdataMem::Clwb { disas } => {
            // *HAVE_WRITES.lock().unwrap() = true;
            send_msg(TraceMessage::Pmem(PmemTraceEntry::Clwb {
                address: address.try_into().unwrap(),
                mnemonic: disas.to_string(),
                metadata: Metadata::default(),
            }));
        }
        UserdataMem::ReadWrite { nt: is_nt } => {
            let is_store = unsafe { qp::qemu_plugin_mem_is_store(info) };
            if (is_store && should_trace(&conf, TraceOption::PmemWrite))
                || (!is_store && should_trace(&conf, TraceOption::PmemRead))
            {
                let nb = unsafe { 1usize << qp::qemu_plugin_mem_size_shift(info) };
                let mut buf: Vec<u8> = Vec::with_capacity(nb);
                unsafe {
                    // TODO we could now do this with paddr as well.
                    qp::qemu_plugin_vcpu_memory_rw(
                        vcpu_index,
                        vaddr,
                        buf.as_mut_ptr() as *mut ffi::c_void,
                        nb as u64,
                        false,
                        false,
                    );
                    // safety: we assume that nb elements have been read (and are now initialized)
                    buf.set_len(nb);
                }

                if is_store {
                    send_msg(TraceMessage::Pmem(PmemTraceEntry::Write {
                        address,
                        size: nb,
                        content: buf,
                        non_temporal: *is_nt,
                        metadata: Metadata::default(),
                    }));
                } else {
                    send_msg(TraceMessage::Pmem(PmemTraceEntry::Read {
                        address,
                        size: nb,
                        content: buf,
                    }));
                }
            }
        }
    }
}

// TODO instead of having one exec_cb and one mem_cb, we could have several ones, and avoid
// branching inside the callbacks

fn hook_insn(insn: *mut qp::QemuPluginInsn) {
    let conf = CONFIG.read().unwrap();
    let data = unsafe {
        let dataptr = qp::qemu_plugin_insn_data(insn) as *const u8;
        let datasize = qp::qemu_plugin_insn_size(insn);
        if dataptr.is_null() || datasize == 0 {
            panic!("qemu_plugin_insn_(data|size) invalid return value");
        }
        std::slice::from_raw_parts(dataptr, datasize)
    };
    let this_is_checkpoint = *HAVE_CHECKPOINT_SIGNAL_INSN.lock().unwrap();
    let this_is_status_checkpoint = *HAVE_CHECKPOINT_STATUS_SIGNAL_INSN.lock().unwrap();
    let checkpoint_signal_insn: [u8; 5] = [0xb8, 0x70, 0x65, 0x72, 0x6d];
    let checkpoint_status_signal_insn: [u8; 5] = [0xb8, 0x73, 0x70, 0x72, 0x6d];
    // next instruction coming up is going to be a memory write with the value of the checkpoint
    // we set this globally at the end of the function so that the next invocation sees it
    *HAVE_CHECKPOINT_SIGNAL_INSN.lock().unwrap() = data == &checkpoint_signal_insn[..];
    *HAVE_CHECKPOINT_STATUS_SIGNAL_INSN.lock().unwrap() =
        data == &checkpoint_status_signal_insn[..];

    let mut decoder = Decoder::new(64, data, DecoderOptions::NONE);
    let decoded_insn = decoder.decode();
    if decoded_insn.is_invalid() {
        // if cfg!(vinter_trace_insn_invalid = "panic") {
        //     panic!("invalid instruction: {:02x?}", data);
        // } else if cfg!(vinter_trace_insn_invalid = "print") {
        //     println!("vinter_plugin: invalid instruction: {:02x?}", data);
        //     // NOTE: this leaks memory
        //     let qemu_disas = unsafe {
        //         ffi::CStr::from_ptr(qp::qemu_plugin_insn_disas(insn))
        //             .to_str()
        //             .unwrap()
        //     };
        //     println!("vinter_plugin:  {}", qemu_disas);
        // }
        return;
    }
    let disas = decoded_insn.to_string();

    let maybe_exec_udat = match decoded_insn.mnemonic() {
        Mnemonic::Wbinvd => should_trace(&conf, TraceOption::PmemFlush).then(|| {
            Box::new(UserdataExec::Wbinvd {
                disas: disas.clone(),
            })
        }),
        Mnemonic::Mfence | Mnemonic::Sfence => {
            should_trace(&conf, TraceOption::PmemFence).then(|| {
                Box::new(UserdataExec::Fence {
                    disas: disas.clone(),
                })
            })
        }
        _ => None,
    };

    if let Some(mut exec_udat) = maybe_exec_udat {
        unsafe {
            qp::qemu_plugin_register_vcpu_insn_exec_cb(
                insn,
                Some(my_vcpu_insn_exec_cb),
                qp::QEMU_PLUGIN_CB_R_REGS,
                &mut *exec_udat as *mut _ as *mut ffi::c_void,
            );
        }
        USERDATA_EXEC_VEC.lock().unwrap().push(exec_udat);
    }

    let trace_rw =
        should_trace(&conf, TraceOption::PmemRead) || should_trace(&conf, TraceOption::PmemWrite);
    // we do some filtering of mem events inside the callback, because we don't know at this point (and QEMU is weird)
    let maybe_mem_udat = match decoded_insn.mnemonic() {
        _ if this_is_checkpoint || this_is_status_checkpoint => {
            if this_is_status_checkpoint {
                Some(Box::new(UserdataMem::StatusHypercall))
            } else {
                Some(Box::new(UserdataMem::Hypercall)) // always checkpoint,
                                                       // because we use it
                                                       // for pmem init
            }
        }
        Mnemonic::Clflush => should_trace(&conf, TraceOption::PmemFlush)
            .then(|| Box::new(UserdataMem::Clflush { disas })),
        Mnemonic::Clflushopt => should_trace(&conf, TraceOption::PmemFlush)
            .then(|| Box::new(UserdataMem::Clflushopt { disas })),
        Mnemonic::Clwb => should_trace(&conf, TraceOption::PmemFlush)
            .then(|| Box::new(UserdataMem::Clwb { disas })),
        Mnemonic::Movntdq
        | Mnemonic::Movntdqa
        | Mnemonic::Movnti
        | Mnemonic::Movntpd
        | Mnemonic::Movntps
        | Mnemonic::Movntq
        | Mnemonic::Movntsd
        | Mnemonic::Movntss => trace_rw.then(|| Box::new(UserdataMem::ReadWrite { nt: true })),
        _ => trace_rw.then(|| Box::new(UserdataMem::ReadWrite { nt: false })),
    };

    if let Some(mut mem_udat) = maybe_mem_udat {
        unsafe {
            qp::qemu_plugin_register_vcpu_mem_cb(
                insn,
                Some(my_vcpu_mem_cb),
                qp::QEMU_PLUGIN_CB_R_REGS,
                qp::QEMU_PLUGIN_MEM_RW,
                &mut *mem_udat as *mut _ as *mut ffi::c_void,
            );
        }
        USERDATA_MEM_VEC.lock().unwrap().push(mem_udat);
    }
}

fn initialize_pmem_area() {
    let mut have_pmem_init = HAVE_PMEM_INIT.lock().unwrap();
    if *have_pmem_init {
        panic!("pmem initialized twice");
    }
    *have_pmem_init = true;

    let conf = CONFIG.read().unwrap();
    if conf.pmem_len == 0 {
        // no pmem
        return;
    }
    let mut data = match &conf.pmem_base_image_path {
        Some(path) => {
            if !conf.is_json_output {
                eprintln!("vinter_plugin: initialize pmem from file {}", path);
            }
            let content = std::fs::read(path).unwrap();
            if content.len() != conf.pmem_len as usize {
                panic!("pmem_base_image file has the wrong size");
            }
            content
        }
        None => {
            if !conf.is_json_output {
                eprintln!("vinter_plugin: initialize pmem as zero");
            }
            vec![0u8; conf.pmem_len as usize]
        }
    };
    unsafe {
        qp::qemu_plugin_vcpu_memory_rw(
            0,
            conf.pmem_start,
            data.as_mut_ptr() as *mut ffi::c_void,
            conf.pmem_len,
            true,
            true,
        )
    };
    if !conf.is_json_output {
        eprintln!("vinter_plugin: pmem initialized");
    }
}

fn write_pmem_area_to_file() {
    let have_pmem_init = *HAVE_PMEM_INIT.lock().unwrap();
    if !have_pmem_init {
        panic!("pmem not initialized");
    }

    let conf = CONFIG.read().unwrap();
    if conf.pmem_len == 0 {
        // no pmem
        return;
    }
    let mut data = vec![0u8; conf.pmem_len as usize];
    unsafe {
        qp::qemu_plugin_vcpu_memory_rw(
            0,
            conf.pmem_start,
            data.as_mut_ptr() as *mut ffi::c_void,
            conf.pmem_len,
            false,
            true,
        )
    };
    match &conf.pmem_base_image_path {
        Some(path) => {
            if !conf.is_json_output {
                eprintln!("vinter_plugin: write pmem to file {}", path);
            }
            std::fs::write(path, data).unwrap();
        }
        None => {
            if !conf.is_json_output {
                eprintln!("vinter_plugin: pmem not written to file");
            }
        }
    }
}

#[no_mangle]
extern "C" fn my_vcpu_tb_trans_cb(_id: qp::QemuPluginId, tb: *mut qp::QemuPluginTb) {
    let n = unsafe { qp::qemu_plugin_tb_n_insns(tb) };
    for i in 0..n {
        let insn = unsafe { qp::qemu_plugin_tb_get_insn(tb, i) };
        hook_insn(insn);
    }
}

#[no_mangle]
extern "C" fn my_atexit_cb(_id: qp::QemuPluginId, _userdata: *mut ffi::c_void) {
    // now we can drop the userdata
    USERDATA_MEM_VEC.lock().unwrap().clear();
    USERDATA_EXEC_VEC.lock().unwrap().clear();

    // collect writer thread
    let wt = mem::take(&mut *WRITER_THREAD.lock().unwrap()).unwrap();
    wt.done_send
        .send(())
        .expect("couldn't signal writer thread termination");
    wt.handle.join().expect("couldn't join writer thread");
}

#[no_mangle]
pub extern "C" fn qemu_plugin_install(
    id: qp::QemuPluginId,
    _info: *const qp::QemuInfo,
    argc: ffi::c_int,
    argv: *mut *mut ffi::c_char,
) -> ffi::c_int {
    // create config
    let argc: usize = argc.try_into().unwrap();
    let argv_slice = unsafe { std::slice::from_raw_parts(argv, argc) };
    let mut args = Vec::new();
    for i in 0..argc {
        let arg = unsafe { ffi::CStr::from_ptr(argv_slice[i]).to_str().unwrap() };
        args.push(arg);
    }
    let mut conf = TcgPluginConfig {
        pmem_start: 0,
        pmem_len: 0,
        pmem_base_image_path: None,
        trace_what: EnumSet::empty(),
        begin_where: QEMUBeginWhere::all(),
        out_trace_file: String::new(),
        save_pmem_to_file: false,
        is_json_output: false,
        trace_pipe: String::new(),
    };

    for arg in args {
        let (key, value) = arg.split_once("=").expect("invalid argument");
        // TODO return 1 instead of unwrap
        match key {
            "pmem_start" => {
                conf.pmem_start = value.parse().unwrap();
            } // TODO might overflow if we set pmem_start but not pmem_len
            "pmem_len" => {
                conf.pmem_len = value.parse().unwrap();
            }
            "trace_what" => {
                let trace_what_args: Vec<&str> = value.split("/").collect();
                for arg in trace_what_args {
                    match TraceOption::from_qemu_str(arg) {
                        Ok(opt) => {
                            conf.trace_what.insert(opt);
                        }
                        Err(()) => panic!("unknown trace_what argument: {}", arg),
                    }
                }
            }
            "begin_where" => {
                conf.begin_where = QEMUBeginWhere::from_string(value).unwrap();
            }
            "pmem_base_image_path" => {
                conf.pmem_base_image_path = Some(value.to_string());
            }
            "out_trace_file" => {
                conf.out_trace_file = value.to_string();
            }
            "save_pmem_to_file" => {
                conf.save_pmem_to_file = value.parse().unwrap();
            }
            "is_json_output" => {
                conf.is_json_output = value.parse().unwrap();
            }
            "trace_pipe" => {
                conf.trace_pipe = value.to_string();
            }
            _ => panic!("unknown argument: {}", key),
        }
    }

    unsafe {
        // NOTE: removed performance optimization for post-failure tracing because we
        // initialize pmem area inside the mem callback
        qp::qemu_plugin_register_vcpu_tb_trans_cb(id, Some(my_vcpu_tb_trans_cb));
        qp::qemu_plugin_register_atexit_cb(
            id,
            Some(my_atexit_cb),
            std::ptr::null_mut::<ffi::c_void>(),
        );
    }

    let trace_out = new_trace_writer_bin(
        File::create(&conf.out_trace_file).expect("could not open out_trace_file"),
    );

    let pipe_in = OpenOptions::new()
        .write(true)
        .append(true)
        .open(&format!("{}.in", conf.trace_pipe))
        .unwrap();
    let pipe_writer = BufWriter::new(pipe_in);

    // We use a separate lock for begin_where to avoid deadlocks.
    *BEGIN_WHERE.lock().unwrap() = std::mem::take(&mut conf.begin_where);
    *CONFIG.write().unwrap() = conf;

    // create writer thread
    let (trace_send, trace_recv) = crossbeam_channel::unbounded::<TraceMessage>();
    let (done_send, done_recv) = crossbeam_channel::bounded(0);
    let handle = std::thread::spawn(move || {
        writer_main(trace_recv, done_recv, trace_out, pipe_writer);
    });
    *WRITER_THREAD.lock().unwrap() = Some(WriterThread {
        trace_send,
        done_send,
        handle,
    });

    0
}

//------------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn vinter_trace_pci_nvme_read(
    _c_cid: u16,
    _nsid: u32,
    _nlb: u32,
    _count: u64,
    _lba: u64,
) {
    /* ignore */
}

#[no_mangle]
pub extern "C" fn vinter_trace_pci_nvme_write(
    _c_cid: u16,
    _verb: *const ffi::c_char,
    _nsid: u32,
    _nlb: u32,
    _count: u64,
    _lba: u64,
) {
    /* ignore */
}

#[no_mangle]
pub extern "C" fn vinter_trace_pci_nvme_io_cmd(
    _cid: u16,
    _nsid: u32,
    _sqid: u16,
    _opcode: u8,
    opname: *const ffi::c_char,
) {
    if should_trace(&CONFIG.read().unwrap(), TraceOption::NvmeFlush) {
        unsafe {
            match ffi::CStr::from_ptr(opname).to_str().unwrap() {
                "NVME_NVM_CMD_FLUSH" => {
                    send_msg(TraceMessage::NvmeFlush);
                }
                _ => { /* ignore */ }
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn vinter_trace_pci_nvme_blk_read(req: *const ffi::c_void, offset: u64) {
    if should_trace(&CONFIG.read().unwrap(), TraceOption::NvmeRead) {
        send_msg(TraceMessage::PciNvmeBlkRead {
            req: req as u64,
            offset,
        });
    }
}

#[no_mangle]
pub extern "C" fn vinter_trace_pci_nvme_blk_write(req: *const ffi::c_void, offset: u64) {
    if should_trace(&CONFIG.read().unwrap(), TraceOption::NvmeWrite) {
        send_msg(TraceMessage::PciNvmeBlkWrite {
            req: req as u64,
            offset,
        });
    }
}

#[no_mangle]
pub extern "C" fn vinter_trace_pci_nvme_enqueue_req_completion(
    req: *const ffi::c_void,
    status: u16,
) {
    let conf = CONFIG.read().unwrap();
    if (should_trace(&conf, TraceOption::NvmeRead) || should_trace(&conf, TraceOption::NvmeWrite))
        && status == 0
    {
        send_msg(TraceMessage::PciNvmeEnqueueReqCompletion { req: req as u64 });
    }
}

#[no_mangle]
pub extern "C" fn vinter_trace_dma_blk_read(dbs: *const ffi::c_void, _offset: i64, bytes: i64) {
    if should_trace(&CONFIG.read().unwrap(), TraceOption::NvmeRead) {
        send_msg(TraceMessage::DmaBlkRead {
            dbs: dbs as u64,
            length: bytes,
        });
    }
}

#[no_mangle]
pub extern "C" fn vinter_trace_dma_blk_write(
    dbs: *const ffi::c_void,
    _offset: i64,
    bytes: i64,
    buf: *const ffi::c_void,
) {
    if should_trace(&CONFIG.read().unwrap(), TraceOption::NvmeWrite) {
        let nb: usize = bytes.try_into().unwrap();
        let mut data: Vec<u8> = Vec::with_capacity(nb);
        unsafe {
            std::ptr::copy_nonoverlapping(buf as *const u8, data.as_mut_ptr(), nb);
            data.set_len(nb);
        }
        send_msg(TraceMessage::DmaBlkWrite {
            dbs: dbs as u64,
            length: bytes,
            data,
        });
    }
}

#[no_mangle]
pub extern "C" fn vinter_trace_dma_blk_io(req: *const ffi::c_void, dbs: *const ffi::c_void) {
    let conf = CONFIG.read().unwrap();
    if should_trace(&conf, TraceOption::NvmeRead) || should_trace(&conf, TraceOption::NvmeWrite) {
        send_msg(TraceMessage::DmaBlkIo {
            req: req as u64,
            dbs: dbs as u64,
        });
    }
}
