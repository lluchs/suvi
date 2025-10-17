use std::{cmp::Ordering, collections::BTreeMap};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::trace::TraceEntry;

pub mod config;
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

/// Does this image include NT stores?
#[derive(PartialEq, PartialOrd, Eq, Ord, Debug, Clone, Serialize, Deserialize)]
pub enum IncludeNT {
    /// No NT stores included.
    None,
    /// Partial NT stores included.
    Partial {
        /// How many NT stores to each line are included?
        write_limits: BTreeMap<usize, usize>,
    },
    /// All NT stores included.
    Full,
}

#[derive(PartialEq, PartialOrd, Eq, Ord, Debug, Clone, Serialize, Deserialize)]
pub enum PMCrashPersistenceType {
    /// No PM part of this crash image.
    None,
    /// We always create an image at a checkpoint, even if there are no writes.
    NoWrites,
    /// Image with no pending writes persisted.
    NothingPersisted,
    /// Image with all pending writes persisted.
    FullyPersisted {
        /// Which (previously dirty) lines were persisted to create this image?
        persisted_lines: Vec<usize>,
        /// Were there NT stores to any lines in `persisted_lines`?
        include_nt: IncludeNT,
    },
    /// Image with a subset of all writes persisted.
    StrictSubsetPersisted {
        /// Which lines are persisted? None for eADR cached writes.
        persisted_lines: Option<Vec<usize>>,
        /// Up to which ordered write to these cache lines did we persist?
        /// None for NT stores.
        write_limit: Option<usize>,
        /// Does this image include NT stores?
        include_nt: IncludeNT,
        /// Dirty lines are all lines that are not (fully) persisted in this image.
        dirty_lines: Vec<usize>,
    },
}

#[derive(PartialEq, PartialOrd, Eq, Ord, Debug, Clone, Serialize, Deserialize)]
pub enum NVMeCrashPersistenceType {
    /// No NVMe part of this crash image.
    None,
    /// Image with no pending writes persisted.
    NothingPersisted,
    /// Image with all pending writes persisted.
    FullyPersisted {
        /// Which blocks were persisted to create this image?
        persisted_blocks: Vec<usize>,
    },
    /// Image generated from NVMe random heuristic.
    NVMeRandomImage,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Clone, Serialize, Deserialize)]
pub struct CrashMetadata {
    pub fence_id: usize,
    /// -1 is before the first checkpoint
    pub checkpoint_id: isize,
    pub pm_persistence_type: PMCrashPersistenceType,
    pub nvme_persistence_type: NVMeCrashPersistenceType,
}

macro_rules! hash_impls {
    ($t:ty) => {
        impl $t {
            pub fn new(hash: blake3::Hash) -> Self {
                Self(hash)
            }
            pub fn get_hash(&self) -> blake3::Hash {
                self.0
            }
        }

        impl Ord for $t {
            fn cmp(&self, other: &Self) -> Ordering {
                (self.get_hash().to_hex().to_string()).cmp(&other.get_hash().to_hex().to_string())
            }
        }

        impl PartialOrd for $t {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(
                    self.get_hash()
                        .to_hex()
                        .to_string()
                        .cmp(&other.get_hash().to_hex().to_string()),
                )
            }
        }

        impl std::fmt::Display for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
                write!(f, "{}", self.0.to_hex())
            }
        }
    };
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
pub struct SemanticStateHash(#[serde(with = "hash_format")] blake3::Hash);

hash_impls!(SemanticStateHash);

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
pub struct CrashImageHash(#[serde(with = "hash_format")] blake3::Hash);

hash_impls!(CrashImageHash);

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
    pub originating_images: Vec<ComboCrashImageHash>,
}

/// Did we use a crash image for a heuristic?
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HeuristicState {
    /// No, the crash image was not considered (only fully-persisted crash images are used for the heuristic).
    NotConsidered,
    /// Yes, we applied the heuristic and traced the post-recovery code.
    HeuristicApplied {
        /// Images resulting from subsets of this image.
        heuristic_images: Vec<ComboCrashImageHash>,
        /// Fences where subsets were generated.
        fences: Vec<usize>,
        /// How many lines were read in this image?
        read_lines: usize,
    },
    /// Heuristic was disabled, we used a subset of all modified lines.
    AllConsidered,
}

mod combo_hash_format {
    use serde::{self, Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(hash: String, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&hash)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<String, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(s)
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)]
pub struct ComboCrashImageHash {
    pub pmem: Option<CrashImageHash>,
    pub nvme: Option<CrashImageHash>,
}

impl ComboCrashImageHash {
    pub fn new(pmem: Option<CrashImageHash>, nvme: Option<CrashImageHash>) -> ComboCrashImageHash {
        ComboCrashImageHash { pmem, nvme }
    }

    pub fn from_hash(hash: String) -> Result<ComboCrashImageHash, anyhow::Error> {
        let hashes: Vec<&str> = hash.split("|").collect();
        let pmem = match hashes[0] {
            "-" => None,
            hash => Some(CrashImageHash::new(blake3::Hash::from_hex(hash).unwrap())),
        };
        let nvme = match hashes[1] {
            "-" => None,
            hash => Some(CrashImageHash::new(blake3::Hash::from_hex(hash).unwrap())),
        };
        Ok(ComboCrashImageHash::new(pmem, nvme))
    }

    pub fn get_combo_hash_string(&self) -> String {
        format!(
            "{}|{}",
            match &self.pmem {
                Some(hash) => hash.get_hash().to_hex().to_string(),
                None => "-".to_string(),
            },
            match &self.nvme {
                Some(hash) => hash.get_hash().to_hex().to_string(),
                None => "-".to_string(),
            }
        )
    }

    pub fn get_pmem_hash(&self) -> Option<CrashImageHash> {
        self.pmem
    }

    pub fn get_nvme_hash(&self) -> Option<CrashImageHash> {
        self.nvme
    }
}

impl Serialize for ComboCrashImageHash {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        combo_hash_format::serialize((*self.get_combo_hash_string()).to_string(), serializer)
    }
}

impl<'de> Deserialize<'de> for ComboCrashImageHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let hash = combo_hash_format::deserialize(deserializer)?;
        Ok(ComboCrashImageHash::from_hash(hash).unwrap())
    }
}

impl Ord for ComboCrashImageHash {
    fn cmp(&self, other: &Self) -> Ordering {
        self.get_combo_hash_string()
            .cmp(&other.get_combo_hash_string())
    }
}

impl PartialOrd for ComboCrashImageHash {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(
            self.get_combo_hash_string()
                .cmp(&other.get_combo_hash_string()),
        )
    }
}

impl std::fmt::Display for ComboCrashImageHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        write!(f, "{}", self.get_combo_hash_string())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ComboCrashImage {
    pub hash: ComboCrashImageHash,
    pub heuristic: HeuristicState,
    pub originating_crashes: Vec<CrashMetadata>,
}

impl ComboCrashImage {
    pub fn new(combohash: ComboCrashImageHash) -> ComboCrashImage {
        ComboCrashImage {
            hash: combohash,
            heuristic: HeuristicState::NotConsidered,
            originating_crashes: Vec::new(),
        }
    }

    /// Combines a PM and an NVMe crash image.
    /// Both images must not have a counterpart and must have exactly one originating crash.
    pub fn combine(
        pm: Option<&ComboCrashImage>,
        nvme: Option<&ComboCrashImage>,
    ) -> ComboCrashImage {
        match (pm, nvme) {
            (None, None) => panic!("ComboCrashImage::combine called with no images"),
            (None, Some(nvme)) => nvme.clone(),
            (Some(pm), None) => pm.clone(),
            (Some(pm), Some(nvme)) => {
                assert!(pm.hash.nvme.is_none());
                assert!(nvme.hash.pmem.is_none());
                assert!(nvme.originating_crashes.len() == 1);
                let mut combo = pm.clone();
                combo.hash.nvme = nvme.hash.nvme;
                let nvme_pt = &nvme.originating_crashes[0].nvme_persistence_type;
                for c in combo.originating_crashes.iter_mut() {
                    c.nvme_persistence_type = nvme_pt.clone();
                }
                combo
            }
        }
    }
}
