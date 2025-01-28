use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt::Display};


/// Format of the VM definition.
#[derive(Debug, PartialEq, Deserialize, Clone)]
pub struct VM {
    /// Start of PMEM area in physical memory.
    pub pmem_start: u64,
    /// Length of PMEM area in physical memory.
    pub pmem_len: u64,
    /// qemu -m argument
    pub mem: String,
    /// shell prompt for panda automation
    pub prompt: String,
    /// additional free-form qemu arguments
    pub qemu_args: Vec<String>,
    /// path to Linux kernel System.map file
    pub system_map: String,
    /// Apply WineFS Workarounds
    pub wine_workaround: bool,
    pub load_pmem: Option<String>,
    pub run_on_pmem: bool,
    pub run_on_nvme: bool,
    pub kernel: String,
    pub initrd: String,

}

/// Format of the VM configuration file.
#[derive(Debug, PartialEq, Deserialize, Clone)]
pub struct Config {
    pub commands: HashMap<String, String>,
    pub vm: VM,
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize, ValueEnum)]
pub enum CrashImageGenerator {
    None,
    Heuristic,
    FailurePointTree,
}

impl Display for CrashImageGenerator {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            CrashImageGenerator::None => write!(f, "None"),
            CrashImageGenerator::Heuristic => write!(f, "Default"),
            CrashImageGenerator::FailurePointTree => write!(f, "FPT"),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize, ValueEnum)]
pub enum CacheMode {
    Volatile,
    Persistent,
}

impl Display for CacheMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheMode::Volatile => write!(f, "volatile"),
            CacheMode::Persistent => write!(f, "persistent"),
        }
    }
}

/// Crash image generator options.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrashImageGeneratorOptions {
    /// The crash image generator algorithm to use.
    pub algorithm: CrashImageGenerator,
    /// Are caches persistent?
    pub cache_mode: CacheMode,
    /// Order of maximum number of (random) subsets to generate at each fence.
    pub max_subsets_log2: u32,
    /// Number of partial write images to generate for each combination of cache lines.
    pub max_partial_write_count: u32,
}

impl Default for CrashImageGeneratorOptions {
    fn default() -> Self {
        CrashImageGeneratorOptions {
            algorithm: CrashImageGenerator::Heuristic,
            cache_mode: CacheMode::Volatile,
            max_subsets_log2: 4,
            max_partial_write_count: 16,
        }
    }
}

/// Format of a test configuration file.
#[derive(Debug, PartialEq, Deserialize, Clone)]
pub struct Test {
    pub trace_cmd_suffix: String,
    pub checkpoint_range: Option<(isize, isize)>,
    pub dump_cmd_suffix: String,
    pub load_pmem: Option<String>,
}
