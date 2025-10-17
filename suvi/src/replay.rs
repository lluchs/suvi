use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, Write},
    path::PathBuf,
};

use anyhow::{Context, Result};
use colored::Colorize;
use itertools::Itertools;
use memory_image::MemoryImageMmap;
use suvi_common::{
    config::CrashImageGeneratorOptions,
    trace::{PmemTraceEntry, TraceEntry},
    ComboCrashImage, ComboCrashImageHash, HeuristicState, PMCrashPersistenceType,
};
use suvi_pipeline::{
    AccessedMemory, DisplayDirtyCacheLine, MemoryReplayer, NvmeDevice, X86PersistentMemory,
};

pub fn process_trace(
    pmem_len: usize,
    detail_fences: Vec<usize>,
    include_unpersisted: bool,
    trace: PathBuf,
    output: Option<PathBuf>,
) -> Result<()> {
    {
        let pmem_image = MemoryImageMmap::new_in(&trace.parent().unwrap(), pmem_len)?;
        let nvme_image = MemoryImageMmap::new_in(&trace.parent().unwrap(), pmem_len)?;
        let options = CrashImageGeneratorOptions::default();
        let pmem_mem = X86PersistentMemory::new(pmem_image, options, None)?;
        let nvme_device = NvmeDevice::new(nvme_image.to_vec());
        let mut replayer =
            MemoryReplayer::new(Some(pmem_mem), Some(nvme_device), &trace.parent().unwrap());
        let mem = replayer.pmem_mem.clone();
        let detail_fences: HashSet<usize> = detail_fences.into_iter().collect();
        let dir = trace.parent().unwrap();
        // Find heuristic images to mark read lines in the output later.
        let fence_to_heuristic_image: Option<HashMap<usize, ComboCrashImageHash>> =
            if let Ok(crash_images_file) = File::open(dir.join("crash_images/index.yaml")) {
                let crash_images: HashMap<ComboCrashImageHash, ComboCrashImage> =
                    serde_yaml::from_reader(&crash_images_file)
                        .context("Unable to parse crash_images/index.yaml")?;
                Some(
                    crash_images
                        .into_values()
                        .filter(|crash_image| {
                            matches!(
                                crash_image.heuristic,
                                HeuristicState::HeuristicApplied { .. }
                            )
                        })
                        .flat_map(|crash_image| {
                            crash_image
                                .originating_crashes
                                .iter()
                                .filter(|crash| {
                                    matches!(
                                        crash.pm_persistence_type,
                                        PMCrashPersistenceType::FullyPersisted { .. }
                                    )
                                })
                                .map(|crash| (crash.fence_id, crash_image.hash.clone()))
                                .collect_vec()
                        })
                        .collect(),
                )
            } else {
                None
            };
        let f = File::open(&trace).context("could not open trace file")?;
        let mut reader = BufReader::new(f);
        for entry in replayer.process_trace(&mut reader) {
            match entry? {
                TraceEntry::Pmem { id, event } => match event {
                    PmemTraceEntry::Fence { .. } if detail_fences.contains(&id) => {
                        println!("fence id {}", id);
                        // Try to read heuristic result to show in output below.
                        let accessed = if let Some(file) = fence_to_heuristic_image
                            .as_ref()
                            .and_then(|map| map.get(&id))
                            .and_then(|hash| {
                                File::open(dir.join(format!("recovery_traces/{}.bin", hash))).ok()
                            }) {
                            let (success, accessed) =
                                AccessedMemory::from_trace(BufReader::new(file))?;
                            if !success {
                                println!("  {}", "recovery tracing failey".yellow());
                            }
                            accessed
                        } else {
                            AccessedMemory::new()
                        };
                        let mem = mem.borrow();
                        for (line_number, line) in mem.dirty_lines.iter() {
                            println!("  line {}", line_number);
                            println!(
                                "{}",
                                pad_lines(
                                    &format!(
                                        "{}",
                                        DisplayDirtyCacheLine {
                                            line,
                                            accessed: accessed.lines.get(&line_number).copied()
                                        }
                                    ),
                                    4
                                )
                            );
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        let mut mem = replayer.pmem_mem.borrow_mut();
        mem.print_unpersisted();
        if include_unpersisted {
            mem.persist_unpersisted();
        }
        if let Some(path) = output {
            let mut out = File::create(path).context("could not create output file")?;
            out.write(mem.memory_content())
                .context("could not write output file")?;
        }
    }
    Ok(())
}

/// Add n spaces of padding to each line in s.
fn pad_lines(s: &str, n: usize) -> String {
    s.split("\n")
        .map(|line| format!("{:width$}{}", "", line, width = n))
        .join("\n")
}
