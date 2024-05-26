use std::io::{BufRead, Read, Write};

use enumset::{EnumSet, EnumSetType};

use anyhow::{bail, Context, Result};
use bincode::{Decode, Encode};
use serde::{Deserialize, Serialize};

const BINCODE_CONFIG: bincode::config::Configuration = bincode::config::standard();

#[derive(Debug, Default, Clone, Encode, Decode)]
pub struct Metadata {
    /// current program counter
    pub pc: u64,
    /// currently in kernel mode?
    pub in_kernel: bool,
    /// kernel stack trace (frame pointer walk)
    pub kernel_stacktrace: Vec<u64>,
}

#[derive(Debug, Encode, Decode, Clone)]
pub enum TraceEntry {
    Write {
        id: usize,
        address: usize,
        size: usize,
        content: Vec<u8>,
        non_temporal: bool,
        metadata: Metadata,
    },
    Fence {
        id: usize,
        mnemonic: String,
        metadata: Metadata,
    },
    Flush {
        id: usize,
        mnemonic: String,
        address: usize,
        metadata: Metadata,
    },
    Read {
        id: usize,
        address: usize,
        size: usize,
        content: Vec<u8>,
    },
    Hypercall {
        id: usize,
        action: String,
        value: String,
    },
}

#[derive(Debug)]
pub enum IDTraceEntry {
    Write { id: usize },
    Fence { id: usize },
    Flush { id: usize },
    Read { id: usize },
    Hypercall { id: usize },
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
            TraceEntry::Write { id, .. } => IDTraceEntry::Write { id: *id },
            TraceEntry::Fence { id, .. } => IDTraceEntry::Fence { id: *id },
            TraceEntry::Flush { id, .. } => IDTraceEntry::Flush { id: *id },
            TraceEntry::Read { id, .. } => IDTraceEntry::Read { id: *id },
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

/// Parse a textual trace file.
pub fn parse_trace_file_text(file: impl BufRead) -> impl Iterator<Item = Result<TraceEntry>> {
    file.lines().enumerate().filter_map(move |(id, line)| {
        lift_option((move || {
            let line = line?;
            let lineno = id + 1;
            let cols: Vec<&str> = line.split(",").collect();
            Ok(match cols[0] {
                "write" => {
                    if cols.len() != 6 {
                        bail!("line {}: wrong number of write arguments", lineno);
                    }
                    let address: usize = cols[1]
                        .parse::<usize>()
                        .with_context(|| format!("line {}: invalid address", lineno))?;
                    let size: usize = cols[2]
                        .parse::<usize>()
                        .with_context(|| format!("line {}: invalid size", lineno))?;
                    let content = hex::decode(cols[3])
                        .with_context(|| format!("line {}: invalid content", lineno))?;
                    let non_temporal = match cols[4] {
                        "True" | "true" => true,
                        "False" | "false" => false,
                        other => {
                            bail!("line {}: invalid NT flag {}", lineno, other);
                        }
                    };
                    Some(TraceEntry::Write {
                        id,
                        address,
                        size,
                        content,
                        non_temporal,
                        metadata: Default::default(),
                    })
                }
                "insn" => {
                    if cols.len() != 4 {
                        bail!("line {}: wrong number of insn arguments", lineno);
                    }
                    let insn = cols[1];
                    let address = if cols[2] == "" {
                        None
                    } else {
                        // address might be outside of PMEM area, skip these silently ("performance bug")
                        Some(
                            cols[2]
                                .parse::<usize>()
                                .with_context(|| format!("line {}: invalid address", lineno))?,
                        )
                    };
                    match insn {
                        "mfence" | "sfence" | "wbinvd" | "xchg" => Some(TraceEntry::Fence {
                            id,
                            mnemonic: insn.to_string(),
                            metadata: Default::default(),
                        }),
                        "clwb" | "clflush" => address.map(|address| TraceEntry::Flush {
                            id,
                            mnemonic: insn.to_string(),
                            address,
                            metadata: Default::default(),
                        }),
                        other => {
                            bail!("line {}: unsupported instruction {}", lineno, other);
                        }
                    }
                }
                "read" => {
                    if cols.len() != 4 {
                        bail!("line {}: wrong number of read arguments", lineno);
                    }
                    let address: usize = cols[1]
                        .parse::<usize>()
                        .with_context(|| format!("line {}: invalid address", lineno))?;
                    let size: usize = cols[2]
                        .parse::<usize>()
                        .with_context(|| format!("line {}: invalid size", lineno))?;
                    let content = hex::decode(cols[3])
                        .with_context(|| format!("line {}: invalid content", lineno))?;
                    Some(TraceEntry::Read {
                        id,
                        address,
                        size,
                        content,
                    })
                }
                "hypercall" => {
                    if cols.len() != 3 {
                        bail!("line {}: wrong number of hypercall arguments", lineno);
                    }
                    Some(TraceEntry::Hypercall {
                        id,
                        action: cols[1].into(),
                        value: cols[2].into(),
                    })
                }
                op => {
                    bail!("unsupported operation {}", op);
                }
            })
        })())
    })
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

    Checkpoint,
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

            TraceOption::Checkpoint => "checkpoint",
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

            "checkpoint" => Ok(TraceOption::Checkpoint),

            _ => Err(()),
        }
    }
}

#[derive(Debug)]
pub struct TcgPluginConfig {
    pub pmem_start: u64,
    pub pmem_len: u64,
    pub pmem_base_image_path: Option<String>,
    pub trace_what: EnumSet<TraceOption>,
    pub out_trace_file: String,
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
            s.push_str(format!(",trace_what={}", trace_what_string).as_str());
        }
        s.push_str(format!(",out_trace_file={}", self.out_trace_file).as_str());
        s
    }
}

#[derive(Debug, Encode, Serialize, Deserialize)]
pub enum PmemEvent {
    Read {
        address: u64,
        size: u64,
        content: Vec<u8>,
    },
    Write {
        address: u64,
        size: u64,
        content: Vec<u8>,
        non_temporal: bool,
    },
    Fence,
    Clflush {
        address: u64,
    },
    Clflushopt {
        address: u64,
    },
    Clwb {
        address: u64,
    },
    Wbinvd,
}

#[derive(Debug, Encode, Serialize, Deserialize)]
pub enum NvmeEvent {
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

#[derive(Debug, Encode, Serialize, Deserialize)]
pub enum QEMUTraceEntry {
    Pmem { id: u64, event: PmemEvent },
    Nvme { id: u64, event: NvmeEvent },
    Checkpoint { id: u64, value: u8 },
}

impl QEMUTraceEntry {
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
}
