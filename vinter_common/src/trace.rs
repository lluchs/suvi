use std::io::{BufRead, Read, Write};

use enumset::{EnumSet, EnumSetType};

use anyhow::Result;
use bincode::{Decode, Encode};
use serde::{Deserialize, Serialize};

const BINCODE_CONFIG: bincode::config::Configuration = bincode::config::standard();

#[derive(Debug, Default, Clone, Encode, Decode, Deserialize, Serialize)]
pub struct Metadata {
    /// current program counter
    pub pc: u64,
    /// currently in kernel mode?
    pub in_kernel: bool,
    /// kernel stack trace (frame pointer walk)
    pub kernel_stacktrace: Vec<u64>,
}

#[derive(Debug, Encode, Decode, Clone, Deserialize, Serialize)]
pub enum PmemTraceEntry {
    Write {
        address: u64,
        size: usize,
        content: Vec<u8>,
        non_temporal: bool,
        metadata: Metadata,
    },
    Fence {
        mnemonic: String,
        metadata: Metadata,
    },
    Clflush {
        mnemonic: String,
        address: u64,
        metadata: Metadata,
    },
    Clflushopt {
        mnemonic: String,
        address: u64,
        metadata: Metadata,
    },
    Clwb {
        mnemonic: String,
        address: u64,
        metadata: Metadata,
    },
    Read {
        address: u64,
        size: usize,
        content: Vec<u8>,
    },
    Wbinvd,
}

#[derive(Clone, Debug, Decode, Encode, Serialize, Deserialize)]
pub enum NvmeTraceEntry {
    Read {
        offset: u64,
        length: u64,
    },
    Write {
        offset: u64,
        length: u64,
        data: Vec<u8>,
    },
    Flush,
}

#[derive(Clone, Debug, Decode, Encode, Serialize, Deserialize)]
pub enum TraceEntry {
    Pmem {
        id: usize,
        event: PmemTraceEntry,
    },
    Nvme {
        id: usize,
        event: NvmeTraceEntry,
    },
    Hypercall {
        id: usize,
        action: String,
        value: u8,
    },
}

#[derive(Debug)]
pub enum IDTraceEntry {
    Write { id: usize },
    Fence { id: usize },
    Flush { id: usize },
    Clflush { id: usize },
    Clflushopt { id: usize },
    Clwb { id: usize },
    Read { id: usize },
    Hypercall { id: usize },
    Wbinvd,
}

impl TraceEntry {
    pub fn decode_from_std_read<R: std::io::Read>(
        src: &mut R,
    ) -> std::result::Result<TraceEntry, bincode::error::DecodeError> {
        bincode::decode_from_std_read(src, BINCODE_CONFIG)
    }

    pub fn encode_into_std_write<W: std::io::Write>(
        &self,
        dst: &mut W,
    ) -> std::result::Result<usize, bincode::error::EncodeError> {
        bincode::encode_into_std_write(self, dst, BINCODE_CONFIG)
    }

    pub fn to_id_entry(&self) -> IDTraceEntry {
        match self {
            TraceEntry::Pmem { id, event } => match event {
                PmemTraceEntry::Write { .. } => IDTraceEntry::Write { id: *id },
                PmemTraceEntry::Fence { .. } => IDTraceEntry::Fence { id: *id },
                PmemTraceEntry::Clflush { .. } => IDTraceEntry::Clflush { id: *id },
                PmemTraceEntry::Clflushopt { .. } => IDTraceEntry::Clflushopt { id: *id },
                PmemTraceEntry::Clwb { .. } => IDTraceEntry::Clwb { id: *id },
                PmemTraceEntry::Read { .. } => IDTraceEntry::Read { id: *id },
                PmemTraceEntry::Wbinvd => IDTraceEntry::Wbinvd,
            },
            TraceEntry::Nvme { id, event } => match event {
                NvmeTraceEntry::Read { .. } => IDTraceEntry::Read { id: *id },
                NvmeTraceEntry::Write { .. } => IDTraceEntry::Write { id: *id },
                NvmeTraceEntry::Flush => IDTraceEntry::Flush { id: *id },
            },
            TraceEntry::Hypercall { id, .. } => IDTraceEntry::Hypercall { id: *id },
        }
    }
}

/// Helper to make filter_map() work with error handling.
fn lift_option<T>(r: Result<Option<T>>) -> Option<Result<T>> {
    match r {
        Ok(None) => None,
        Ok(Some(o)) => Some(Ok(o)),
        Err(e) => Some(Err(e)),
    }
}

pub struct BinTraceIterator<R: Read> {
    file: R,
}

impl<R: Read> Iterator for BinTraceIterator<R> {
    type Item = Result<TraceEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        use bincode::error::DecodeError;
        match TraceEntry::decode_from_std_read(&mut self.file) {
            Ok(e) => Some(Ok(e)),
            Err(DecodeError::UnexpectedEnd) => None,
            Err(e) => Some(Err(e.into())),
        }
    }
}

pub type TraceWriter<W> = snap::write::FrameEncoder<W>;

/// Create a trace writer with compression.
pub fn new_trace_writer_bin<W: Write>(file: W) -> TraceWriter<W> {
    snap::write::FrameEncoder::new(file)
}

/// Parse a binary trace file.
pub fn parse_trace_file_bin<R: BufRead>(file: R) -> BinTraceIterator<snap::read::FrameDecoder<R>> {
    BinTraceIterator {
        file: snap::read::FrameDecoder::new(file),
    }
}

#[derive(Debug, EnumSetType)]
pub enum TraceOption {
    PmemRead,
    PmemWrite,
    PmemFence,
    PmemFlush,

    NvmeRead,
    NvmeWrite,
    NvmeFlush,

    Hypercall,
}

impl TraceOption {
    pub fn to_qemu_str(&self) -> &'static str {
        match self {
            TraceOption::PmemRead => "pmem_read",
            TraceOption::PmemWrite => "pmem_write",
            TraceOption::PmemFence => "pmem_fence",
            TraceOption::PmemFlush => "pmem_flush",

            TraceOption::NvmeRead => "nvme_read",
            TraceOption::NvmeWrite => "nvme_write",
            TraceOption::NvmeFlush => "nvme_flush",

            TraceOption::Hypercall => "hypercall",
        }
    }

    pub fn from_qemu_str(s: &str) -> Result<Self, ()> {
        match s {
            "pmem_read" => Ok(TraceOption::PmemRead),
            "pmem_write" => Ok(TraceOption::PmemWrite),
            "pmem_fence" => Ok(TraceOption::PmemFence),
            "pmem_flush" => Ok(TraceOption::PmemFlush),

            "nvme_read" => Ok(TraceOption::NvmeRead),
            "nvme_write" => Ok(TraceOption::NvmeWrite),
            "nvme_flush" => Ok(TraceOption::NvmeFlush),

            "hypercall" => Ok(TraceOption::Hypercall),

            _ => Err(()),
        }
    }
}

#[derive(Debug)]
pub struct QEMUBeginWhere {
    all: bool,
    pmem_read: bool,
    pmem_write: bool,
    pmem_fence: bool,
    pmem_flush: bool,
    nvme_read: bool,
    nvme_write: bool,
    nvme_flush: bool,
    hypercall: bool,
    active_trace_string: String,
}

/// When to start recording a trace
impl QEMUBeginWhere {
    pub fn all() -> QEMUBeginWhere {
        QEMUBeginWhere {
            all: true,
            pmem_read: true,
            pmem_write: true,
            pmem_fence: true,
            pmem_flush: true,
            nvme_read: true,
            nvme_write: true,
            nvme_flush: true,
            hypercall: true,
            active_trace_string: "any".to_string(),
        }
    }

    pub fn to_string(&self) -> String {
        self.active_trace_string.clone()
    }

    pub fn from_string(s: &str) -> Result<QEMUBeginWhere> {
        let begin_where_args: Vec<&str> = s.split("/").collect();
        let mut begin_where = QEMUBeginWhere::none();
        for arg in begin_where_args {
            match arg {
                "any" => begin_where.enable_all(),
                _ => match TraceOption::from_qemu_str(arg) {
                    Ok(opt) => {
                        begin_where.enable(opt).unwrap();
                    }
                    Err(()) => panic!("unknown begin_where argument: {}", arg),
                },
            }
        }
        Ok(begin_where)
    }

    fn enable_all(&mut self) {
        self.all = true;
    }

    pub fn none() -> QEMUBeginWhere {
        QEMUBeginWhere {
            all: false,
            pmem_read: false,
            pmem_write: false,
            pmem_fence: false,
            pmem_flush: false,
            nvme_read: false,
            nvme_write: false,
            nvme_flush: false,
            hypercall: false,
            active_trace_string: "".to_string(),
        }
    }

    pub fn enable(&mut self, opt: TraceOption) -> Result<()> {
        match opt {
            TraceOption::PmemRead => self.pmem_read = true,
            TraceOption::PmemWrite => self.pmem_write = true,
            TraceOption::PmemFence => self.pmem_fence = true,
            TraceOption::PmemFlush => self.pmem_flush = true,
            TraceOption::NvmeRead => self.nvme_read = true,
            TraceOption::NvmeWrite => self.nvme_write = true,
            TraceOption::NvmeFlush => self.nvme_flush = true,
            TraceOption::Hypercall => self.hypercall = true,
        }
        self.active_trace_string.push_str(opt.to_qemu_str());
        self.active_trace_string.push('/');
        self.active_trace_string.pop(); // remove last separator
        Ok(())
    }

    pub fn should_trace(&mut self, opt: TraceOption) -> bool {
        if self.all {
            return true;
        }
        match opt {
            TraceOption::PmemRead => {
                if self.pmem_read {
                    self.enable_all();
                }
                self.pmem_read
            }
            TraceOption::PmemWrite => {
                if self.pmem_write {
                    self.enable_all();
                }
                self.pmem_write
            }
            TraceOption::PmemFence => {
                if self.pmem_fence {
                    self.enable_all();
                }
                self.pmem_fence
            }
            TraceOption::PmemFlush => {
                if self.pmem_flush {
                    self.enable_all();
                }
                self.pmem_flush
            }
            TraceOption::NvmeRead => {
                if self.nvme_read {
                    self.enable_all();
                }
                self.nvme_read
            }
            TraceOption::NvmeWrite => {
                if self.nvme_write {
                    self.enable_all();
                }
                self.nvme_write
            }
            TraceOption::NvmeFlush => {
                if self.nvme_flush {
                    self.enable_all();
                }
                self.nvme_flush
            }
            TraceOption::Hypercall => {
                if self.hypercall {
                    self.enable_all();
                }
                self.hypercall
            }
        }
    }
}

#[derive(Debug)]
pub struct TcgPluginConfig {
    pub pmem_start: u64,
    pub pmem_len: u64,
    pub pmem_base_image_path: Option<String>,
    pub trace_what: EnumSet<TraceOption>,
    pub begin_where: QEMUBeginWhere,
    pub out_trace_file: String,
    pub save_pmem_to_file: bool,
    pub is_json_output: bool,
    pub trace_pipe: String,
}

impl TcgPluginConfig {
    pub fn to_qemu_plugin_arg_string(&self, plugin_path: &str) -> String {
        // TODO there is probably a nicer way, but intersperse() is unstable
        let maybe_trace_what_string = if self.trace_what.is_empty() {
            None
        } else {
            let mut trace_what_string = String::new();
            for opt in self.trace_what.iter().map(|o| o.to_qemu_str()) {
                trace_what_string.push_str(opt);
                trace_what_string.push('/');
            }
            trace_what_string.pop(); // remove last separator
            Some(trace_what_string)
        };

        let mut s = format!(
            "{},pmem_start={},pmem_len={}",
            plugin_path, self.pmem_start, self.pmem_len,
        );
        if let Some(path) = &self.pmem_base_image_path {
            s.push_str(format!(",pmem_base_image_path={}", path).as_str());
        }
        if let Some(trace_what_string) = maybe_trace_what_string {
            if !self.is_json_output {
                println!("trace_what_string: {}", trace_what_string);
            }
            s.push_str(format!(",trace_what={}", trace_what_string).as_str());
        }
        s.push_str(format!(",begin_where={}", self.begin_where.to_string()).as_str());

        s.push_str(format!(",out_trace_file={}", self.out_trace_file).as_str());
        s.push_str(format!(",save_pmem_to_file={}", self.save_pmem_to_file).as_str());
        s.push_str(format!(",is_json_output={}", self.is_json_output).as_str());
        s.push_str(format!(",trace_pipe={}", self.trace_pipe).as_str());
        s
    }
}
