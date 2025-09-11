use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Write};
use std::path::PathBuf;
use std::time::Instant;

use colored::Colorize;
use futures_executor::{ThreadPool, ThreadPoolBuilder};
use itertools::Itertools;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
extern crate alloc;
use alloc::sync::Arc;
use vinter_common::trace::PmemTraceEntry;

use std::sync::mpsc::channel;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use vinter_common::{
    ComboCrashImage, ComboCrashImageHash, HeuristicState, Mmss, PMCrashPersistenceType,
};

use memory_image::MemoryImageMmap;
use vinter_common::{
    config::{CacheMode, CrashImageGenerator, CrashImageGeneratorOptions},
    trace::TraceEntry,
};
use vinter_trace2img::{
    AccessedMemory, DisplayDirtyCacheLine, GenericCrashImageGenerator, MemoryReplayer, NvmeDevice,
    PartialRerunConfig, WarningType, X86PersistentMemory,
};

#[derive(Parser)]
#[clap(author, version, about, long_about = None)]
struct Cli {
    #[clap(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Process a trace and write the resulting PMEM contents to a file.
    ProcessTrace {
        /// size of PMEM area
        #[clap(long)]
        pmem_len: usize,
        /// print state at these fences
        #[clap(long)]
        detail_fences: Vec<usize>,
        /// include unpersisted lines in output
        #[clap(long)]
        include_unpersisted: bool,
        /// trace file to process (from vinter_trace)
        #[clap(value_parser)]
        trace: PathBuf,
        /// output file for PMEM contents
        #[clap(value_parser)]
        output: Option<PathBuf>,
    },

    /// Analyze a program based on a VM definition YAML file.
    Analyze {
        /// Path to VM definition YAML
        #[clap(value_parser)]
        vm_config: PathBuf,
        /// Path to test definition YAML
        #[clap(value_parser)]
        test_config: Vec<PathBuf>,
        /// Path to output directory. Default "."
        #[clap(long, value_parser)]
        output_dir: Option<PathBuf>,
        /// Number of threads for analyzing multiple tests in parallel.
        #[clap(short, long)]
        threads: Option<usize>,
        #[clap(short, long)]
        cov_dir: Option<PathBuf>,
        #[clap(short, long)]
        /// Generator heuristic used to generate crash images. Options: (n)one, (d)efault, (f)pt.
        generator: Option<String>,
        /// Simulate volatile or persistent (eADR) caches?
        #[clap(long, default_value_t = CacheMode::Volatile)]
        cache_mode: CacheMode,
        #[clap(short, long)]
        /// Create a JSON output instead of the default, human readable text
        json: bool,
        #[clap(long)]
        /// Detect more warnings during analysis.
        additional_warnings: bool,
        #[clap(short, long)]
        /// Show verbose duration timings (always included in json)
        verbose: bool,
        #[clap(short, long)]
        /// Store the kernel stacktrace in the trace. Default: true when using trace analysis or the FPT heuristic, false otherwise
        kernel_stacktrace: bool,
        #[clap(long)]
        /// Only run the trace generation step.
        trace: bool,
        #[clap(long)]
        /// Only run the crash image generation step.
        crash_image: bool,
        #[clap(long)]
        /// Only run the semantic state extraction step.
        semantic_state: bool,
        #[clap(short, long)]
        /// Use the QEMU tracer instead of PANDA.
        qemu_tracer: bool,
    },
}

#[derive(Debug, Serialize)]
struct JSONData {
    vm: String,
    test: String,
    tech: String,
    pmem_fences: usize,
    nvme_flushes: usize,
    crash_images: usize,
    semantic_states: usize,
    warnings: HashMap<WarningType, Vec<String>>,
    failed_recoveries: usize,
    trace_ms: u128,
    crash_image_ms: u128,
    semantic_state_ms: u128,
    total_ms: u128,
}

/// Add n spaces of padding to each line in s.
fn pad_lines(s: &str, n: usize) -> String {
    s.split("\n")
        .map(|line| format!("{:width$}{}", "", line, width = n))
        .join("\n")
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::ProcessTrace {
            pmem_len,
            detail_fences,
            include_unpersisted,
            trace,
            output,
        } => {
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
                                    File::open(dir.join(format!("recovery_traces/{}.bin", hash)))
                                        .ok()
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
        Commands::Analyze {
            vm_config,
            test_config,
            output_dir,
            threads,
            cov_dir,
            generator,
            cache_mode,
            json,
            verbose,
            additional_warnings,
            kernel_stacktrace,
            trace,
            crash_image,
            semantic_state,
            qemu_tracer,
        } => {
            // if no flag is set, we run the full analysis. Enable all steps.
            let rerun_config = if !trace && !crash_image && !semantic_state {
                PartialRerunConfig {
                    full: true,
                    trace: true,
                    crash_image: true,
                    semantic_state: true,
                }
            } else {
                PartialRerunConfig {
                    full: false,
                    trace,
                    crash_image,
                    semantic_state,
                }
            };

            let mut gen_config = CrashImageGenerator::Heuristic;

            if let Some(gen) = generator {
                match &gen[..] {
                    "n" | "none" => {
                        gen_config = CrashImageGenerator::None;
                    }
                    "d" | "default" => {
                        gen_config = CrashImageGenerator::Heuristic;
                    }
                    "f" | "fpt" => {
                        gen_config = CrashImageGenerator::FailurePointTree;
                    }
                    _ => {
                        println!(
                            "Invalid generator specified. Supported options: (n)one, (d)efault, (f)pt"
                        );
                        return Ok(());
                    }
                }
            }
            let generator_options = CrashImageGeneratorOptions {
                algorithm: gen_config,
                cache_mode,
                ..CrashImageGeneratorOptions::default()
            };

            let mut tech_config = gen_config.to_string();
            if kernel_stacktrace {
                if let CrashImageGenerator::FailurePointTree = gen_config {
                    // With FPT, we always collect the kernel stacktrace in the trace, show warning
                    if !json {
                        println!(
                            "The FPT heuristic always collects a kernel stacktrace. Ignoring flag."
                        );
                    }
                } else {
                    tech_config.push_str("+ST");
                }
            }

            let realthreads = threads.unwrap_or_else(|| num_cpus::get());
            let real_out_dir = output_dir.unwrap_or(PathBuf::from("."));
            let pool = ThreadPoolBuilder::new()
                .pool_size(realthreads)
                .create()
                .unwrap();
            let poolguard = Arc::new(Semaphore::new(realthreads));
            let (tx, rx) = channel();

            let shared_cov_dir = cov_dir;

            for single_test in &test_config {
                let txc = tx.clone();
                let vm_config = vm_config.clone();
                let single_test = single_test.clone();
                let real_out_dir = real_out_dir.clone();
                let shared_cov_dir = shared_cov_dir.clone();
                let tech_config = tech_config.clone();
                let generator_options = generator_options.clone();
                let localguard = poolguard.clone();
                let localpool = pool.clone();
                let permit = poolguard.clone().acquire_owned().await.unwrap();

                pool.spawn_ok(async move {
                    let result = run_test_combined(
                        vm_config,
                        single_test,
                        real_out_dir,
                        shared_cov_dir,
                        localpool,
                        localguard,
                        permit,
                        json,
                        kernel_stacktrace,
                        verbose,
                        additional_warnings,
                        generator_options,
                        rerun_config,
                        tech_config,
                        qemu_tracer,
                    )
                    .await;
                    txc.send(result).expect("send failed!");
                });
            }

            for real_gen in rx.iter().take(test_config.len()) {
                real_gen?.merge_cov_files()?;
            }
        }
    }
    Ok(())
}

async fn run_test_combined(
    vm_config: PathBuf,
    test_config: PathBuf,
    output_dir: PathBuf,
    cov_dir: Option<PathBuf>,
    pool: ThreadPool,
    poolguard: Arc<Semaphore>,
    permit: OwnedSemaphorePermit,
    json: bool,
    kernel_stacktrace: bool,
    verbose: bool,
    additional_warnings: bool,
    generator_options: CrashImageGeneratorOptions,
    rerun_config: PartialRerunConfig,
    tech_config: String,
    qemu_tracer: bool,
) -> Result<GenericCrashImageGenerator> {
    let vm = vm_config.file_stem().unwrap().to_str().unwrap().to_string();
    let result = run_test1(
        vm_config,
        test_config,
        output_dir,
        cov_dir,
        json,
        kernel_stacktrace,
        additional_warnings,
        generator_options,
        rerun_config,
        qemu_tracer,
    );
    drop(permit);
    run_test2(
        result,
        rerun_config,
        json,
        verbose,
        vm,
        tech_config,
        &pool,
        &poolguard,
    )
    .await
}

fn run_test1(
    vm_config: PathBuf,
    test_config: PathBuf,
    output_dir: PathBuf,
    cov_dir: Option<PathBuf>,
    json: bool,
    kernel_stacktrace: bool,
    additional_warnings: bool,
    generator_options: CrashImageGeneratorOptions,
    rerun_config: PartialRerunConfig,
    qemu_tracer: bool,
) -> Result<(
    GenericCrashImageGenerator,
    PathBuf,
    usize,
    usize,
    Vec<String>,
)> {
    let mut fences_log_text = "fences";
    if matches!(
        generator_options.algorithm,
        CrashImageGenerator::FailurePointTree
    ) {
        fences_log_text = "fences with writes";
    }

    let mut gen = GenericCrashImageGenerator::new(
        vm_config,
        test_config.clone(),
        output_dir,
        cov_dir,
        generator_options,
        json,
        kernel_stacktrace,
        additional_warnings,
        rerun_config,
        qemu_tracer,
    )?;

    if rerun_config.trace {
        if !json {
            println!("Tracing command...");
        }
        gen.trace_pre_failure()
            .context("pre-failure tracing failed")?;
        if !json {
            println!("Pre-failure trace finished.");
        }
    }

    let mut pmem_fences_with_writes = 0;
    let mut nvme_flushes_with_writes = 0;
    let mut replay_image_missmatches = Vec::new();

    if rerun_config.crash_image {
        if !json {
            println!("Replaying trace...");
        }

        (
            pmem_fences_with_writes,
            nvme_flushes_with_writes,
            replay_image_missmatches,
        ) = gen.replay().context("replay failed")?;

        if !json {
            println!(
                "Replay finished. {} PMEM {} with writes, {} NVMe flushes with writes, {} crash images, {} warnings",
                pmem_fences_with_writes,
                fences_log_text,
                nvme_flushes_with_writes,
                gen.crash_images.len(),
                gen.warnings.len()
            );
            for (what, fences) in &gen.warnings {
                println!("  {:?} x {}", what, fences.len());
            }
        }
    }

    Ok((
        gen,
        test_config,
        pmem_fences_with_writes,
        nvme_flushes_with_writes,
        replay_image_missmatches,
    ))
}

async fn run_test2(
    t1_result: Result<(
        GenericCrashImageGenerator,
        PathBuf,
        usize,
        usize,
        Vec<String>,
    )>,
    rerun_config: PartialRerunConfig,
    json: bool,
    verbose: bool,
    vm: String,
    tech_config: String,
    pool: &ThreadPool,
    poolguard: &Arc<Semaphore>,
) -> Result<GenericCrashImageGenerator> {
    let (
        mut gen,
        test,
        pmem_fences_with_writes,
        nvme_flushes_with_writes,
        replay_image_missmatches,
    ) = t1_result?;

    if rerun_config.semantic_state {
        if !json {
            println!("Extracting semantic states...");
        }
        gen.extract_semantic_states(pool, poolguard)
            .await
            .context(format!(
                "semantic state extraction for {} on {} failed",
                vm,
                test.file_stem().unwrap().to_str().unwrap().to_string()
            ))?;
    }

    let now = Instant::now();

    let mut text_warnings: HashMap<WarningType, Vec<String>> = HashMap::new();

    for (what, fences) in &gen.warnings {
        let mut vec = Vec::new();
        for fence in fences {
            vec.push(fence.to_string());
        }
        text_warnings.insert(what.clone(), vec);
    }

    for missmatch in replay_image_missmatches {
        text_warnings
            .entry(WarningType::ReplayImageMissmatch)
            .or_insert_with(Vec::new)
            .push(missmatch.to_string());
    }

    let json_data = JSONData {
        vm,
        test: test.file_stem().unwrap().to_str().unwrap().to_string(),
        tech: tech_config,
        pmem_fences: pmem_fences_with_writes,
        nvme_flushes: nvme_flushes_with_writes,
        crash_images: gen.crash_images.len(),
        semantic_states: gen.semantic_states.len(),
        warnings: text_warnings,
        failed_recoveries: gen.get_failed_recovery_count(),
        trace_ms: if rerun_config.trace {
            if !rerun_config.crash_image {
                if !rerun_config.semantic_state {
                    now
                } else {
                    gen.get_timing_start_semantic_state_generation()
                }
            } else {
                gen.get_timing_start_crash_image_generation()
            }
            .duration_since(gen.get_timing_trace())
            .as_millis()
        } else {
            0
        },
        crash_image_ms: if rerun_config.crash_image {
            if !rerun_config.semantic_state {
                now
            } else {
                gen.get_timing_start_semantic_state_generation()
            }
            .duration_since(gen.get_timing_start_crash_image_generation())
            .as_millis()
        } else {
            0
        },
        semantic_state_ms: gen
            .get_timing_end_semantic_state_generation()
            .duration_since(gen.get_timing_start_semantic_state_generation())
            .as_millis(),
        total_ms: now.duration_since(gen.get_timing_trace()).as_millis(),
    };

    let output_file = File::create(gen.get_output_dir().join("output.yaml"))?;
    serde_yaml::to_writer(&output_file, &json_data).context("failed writing output.yaml")?;

    if !json {
        println!(
            "State extraction finished. {} unique states, {} failed recovery attempts.",
            gen.semantic_states.len(),
            gen.get_failed_recovery_count()
        );
        if verbose {
            println!("Durations:");
            println!(
                "Trace: {}",
                if rerun_config.trace {
                    if !rerun_config.crash_image {
                        if !rerun_config.semantic_state {
                            now
                        } else {
                            gen.get_timing_start_semantic_state_generation()
                        }
                    } else {
                        gen.get_timing_start_crash_image_generation()
                    }
                    .duration_since(gen.get_timing_trace())
                    .mmss()
                } else {
                    "00:00".to_string()
                },
            );
            println!(
                "Crash Image Generation: {}",
                if rerun_config.crash_image {
                    if !rerun_config.semantic_state {
                        now
                    } else {
                        gen.get_timing_start_semantic_state_generation()
                    }
                    .duration_since(gen.get_timing_start_crash_image_generation())
                    .mmss()
                } else {
                    "00:00".to_string()
                },
            );
            println!(
                "Semantic State Extraction: {}",
                gen.get_timing_end_semantic_state_generation()
                    .duration_since(gen.get_timing_start_semantic_state_generation())
                    .mmss(),
            );
        }
        println!(
            "Total Duration: {}",
            now.duration_since(gen.get_timing_trace()).mmss()
        );
    } else {
        let serialized_json = serde_json::to_string(&json_data).unwrap();
        println!("{}", serialized_json);
    }

    Ok(gen)
}
