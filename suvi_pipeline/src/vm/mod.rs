use anyhow::{bail, Context, Result};
use std::{fs::File, io::BufReader, path::PathBuf, process::ExitStatus};

use vinter_common::{
    trace::{self, TraceEntry},
    ComboCrashImageHash, SemanticState, SemanticStateHash,
};

mod panda;
mod qemu;
pub use panda::Panda;
pub use qemu::Qemu;

use crate::Config;

pub trait VMM: Send + 'static {
    fn new(config: Config) -> Result<Self>
    where
        Self: Sized;
    fn supports_nvme() -> bool;
    fn ensure_boot_snapshot(&self) -> Result<()>;
    fn trace_pre_failure(&self) -> Result<()>;
    fn trace_recovery(&self, crash_img_hash: &ComboCrashImageHash) -> Result<PathBuf>;
    fn extract_state(&self, crash_img_hash: &ComboCrashImageHash) -> Result<SemanticState>;
    fn try_clone(&self) -> Result<Self>
    where
        Self: Sized;
}

pub(crate) fn finish_state_extractor(
    state_file_path: PathBuf,
    status: ExitStatus,
    trace_path: PathBuf,
) -> Result<SemanticState> {
    let hash = SemanticStateHash::new(blake3::hash(&std::fs::read(&state_file_path)?));

    if !status.success() {
        bail!("semantic state extraction failed with status {}", status);
    }

    let mut successful = false;
    for entry in trace::parse_trace_file_bin(BufReader::new(
        File::open(&trace_path).context("could not open trace output file")?,
    )) {
        match entry? {
            TraceEntry::Hypercall { action, .. } if action == "success" => {
                successful = true;
            }
            _ => {}
        }
    }
    Ok(SemanticState {
        hash,
        successful,
        // note: creating an empty Vec does not allocate
        originating_images: Vec::new(),
    })
}
