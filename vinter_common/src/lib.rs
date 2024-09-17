use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::trace::TraceEntry;

pub mod fptree;
pub mod trace;

pub trait Mmss {
    fn mmss(&self) -> String;
}

impl Mmss for std::time::Duration {
    fn mmss(&self) -> String {
        let s = self.as_secs();
        let (m, s) = (s / 60, s % 60);

        format!("{:02}:{:02}", m, s)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BugType {
    RedundantFlush,
    RedundantFence,
    MissingFlush,
    MissingFence,
    OverwrittenUnflushed,
    OverwrittenUnfenced,
    // ImplicitFlush, // Unused, but included in the Mumak design
    UnorderedFlushes,
    None,
}

pub struct Bug {
    pub bug_type: BugType,
    pub checkpoint: isize,
    pub trace_entries: Vec<TraceEntry>,
}

impl Bug {
    pub fn new(bug_type: BugType, checkpoint: isize, trace_entries: Vec<TraceEntry>) -> Bug {
        Bug {
            bug_type,
            checkpoint,
            trace_entries,
        }
    }
}

#[derive(Clone)]
pub struct FPTBug {
    bug_type: BugType,
    checkpoint: isize,
}

impl FPTBug {
    pub fn new(bug_type: BugType, checkpoint: isize) -> FPTBug {
        FPTBug {
            bug_type,
            checkpoint,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CrashPersistenceType {
    /// We always create an image at a checkpoint, even if there are no writes.
    NoWrites,
    /// Image with no pending writes persisted.
    NothingPersisted,
    /// Image with all pending writes persisted.
    FullyPersisted { dirty_lines: Vec<usize> },
    /// Image with a subset of all writes persisted.
    StrictSubsetPersisted {
        /// Which lines are persisted? None for eADR cached writes.
        strict_subset_lines: Option<Vec<usize>>,
        /// Up to which ordered write to these cache lines did we persist?
        /// None for NT stores.
        write_limit: Option<usize>,
        /// Dirty lines are all lines that are not (fully) persisted in this image.
        dirty_lines: Vec<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrashMetadata {
    pub fence_id: usize,
    /// -1 is before the first checkpoint
    pub checkpoint_id: isize,
    pub persistence_type: CrashPersistenceType,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
pub struct SemanticStateHash(#[serde(with = "hash_format")] blake3::Hash);

impl SemanticStateHash {
    pub fn new(hash: blake3::Hash) -> SemanticStateHash {
        SemanticStateHash(hash)
    }
    pub fn get_hash(&self) -> blake3::Hash {
        self.0
    }
}

impl Ord for SemanticStateHash {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.get_hash().to_hex().to_string()).cmp(&other.get_hash().to_hex().to_string())
    }
}

impl PartialOrd for SemanticStateHash {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(
            self.get_hash()
                .to_hex()
                .to_string()
                .cmp(&other.get_hash().to_hex().to_string()),
        )
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
pub struct CrashImageHash(#[serde(with = "hash_format")] blake3::Hash);

impl CrashImageHash {
    pub fn new(hash: blake3::Hash) -> CrashImageHash {
        CrashImageHash(hash)
    }
    pub fn get_hash(&self) -> blake3::Hash {
        self.0
    }
}

impl Ord for CrashImageHash {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.get_hash().to_hex().to_string()).cmp(&other.get_hash().to_hex().to_string())
    }
}

impl PartialOrd for CrashImageHash {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(
            self.get_hash()
                .to_hex()
                .to_string()
                .cmp(&other.get_hash().to_hex().to_string()),
        )
    }
}

impl std::fmt::Display for CrashImageHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        write!(f, "{}", self.0.to_hex())
    }
}

mod hash_format {
    use anyhow::Context;
    use blake3::Hash;
    use serde::{self, Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(hash: &blake3::Hash, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&hash.to_hex())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<blake3::Hash, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(Hash::from_hex(&s).context("failed to parse Hash").unwrap())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticState {
    pub hash: SemanticStateHash,
    pub successful: bool,
    pub originating_images: Vec<CrashImageHash>,
}

/// Did we use a crash image for a heuristic?
#[derive(Debug, Serialize, Deserialize)]
pub enum HeuristicState {
    /// No, the crash image was not considered (only fully-persisted crash images are used for the heuristic).
    NotConsidered,
    /// Yes, we applied the heuristic and traced the post-recovery code.
    HeuristicApplied {
        heuristic_images: Vec<CrashImageHash>,
        modified_lines: usize,
        read_lines: usize,
    },
    /// Heuristic was disabled, we used a subset of all modified lines.
    AllConsidered { modified_lines: usize },
}

/// Describes a crash image and all CrashMetadata that have been discovered to lead to this crash image.
#[derive(Debug, Serialize, Deserialize)]
pub struct CrashImage {
    pub hash: CrashImageHash,
    pub heuristic: HeuristicState,
    pub originating_crashes: Vec<CrashMetadata>,
}

impl CrashImage {
    pub fn new(hash: CrashImageHash) -> CrashImage {
        CrashImage {
            hash,
            heuristic: HeuristicState::NotConsidered,
            originating_crashes: Vec::new(),
        }
    }
}

/// Format of a test configuration file.
#[derive(Debug, PartialEq, Deserialize)]
pub struct Test {
    pub trace_cmd_suffix: String,
    pub checkpoint_range: Option<(isize, isize)>,
    pub dump_cmd_suffix: String,
    pub load_pmem: Option<String>,
}
