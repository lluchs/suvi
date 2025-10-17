use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use colored::Colorize;
use serde::Serialize;
use suvi_common::{config::CacheMode, Mmss};
use suvi_pipeline::tester::{ResultAnalyzer, TraceAnalyzer};

mod pipeline;
mod replay;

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
        /// Write JSON output to this path.
        json: Option<PathBuf>,
        #[clap(long)]
        /// Detect more warnings during analysis.
        additional_warnings: bool,
        #[clap(short, long)]
        /// Show verbose duration timings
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

    /// Read a binary trace file and print a textual representation.
    ReadTrace {
        /// trace file to process (from vinter_trace)
        #[clap(value_parser)]
        trace: PathBuf,

        /// vmlinux file to resolve kernel symbols
        #[clap(long, value_parser)]
        vmlinux: Option<PathBuf>,

        /// how many entries to skip
        #[clap(long)]
        skip: Option<usize>,

        /// how many entries to show after start (does not account for filter)
        #[clap(long)]
        count: Option<usize>,

        /// comma seperated list of entries to filter. Options: all,read,write,fence,clflush,clflushopt,clwb,wbinvd,(flush, to enable all flushes),hypercall
        #[clap(long)]
        filter: Option<String>,

        /// filter entries that access these lines
        #[clap(long)]
        lines: Vec<usize>,
        /// Print PMEM entries
        #[clap(short, long)]
        pmem: bool,
        /// Print NVME entries
        #[clap(short, long)]
        nvme: bool,
    },

    // Analyze a given Trace file
    AnalyzeTrace {
        /// trace file to process (from vinter_trace)
        #[clap(value_parser)]
        trace: PathBuf,

        /// Path to output directory. Default STDOUT
        #[clap(long, value_parser)]
        output_dir: Option<PathBuf>,

        /// vmlinux file to resolve kernel symbols
        #[clap(long, value_parser)]
        vmlinux: Option<PathBuf>,

        #[clap(short, long)]
        /// Create a JSON output instead of the default, human readable text
        json: bool,

        #[clap(short, long)]
        /// Show all trace_entry information
        verbose: bool,
    },

    // Analyze a given Test result
    AnalyzeResult {
        /// Path to the test results (from vinter_trace2img)
        #[clap(value_parser)]
        results: PathBuf,
        /// print diffs for potentially invalid states
        #[clap(long)]
        diff: bool,
        /// enable extra output
        #[clap(short, long)]
        verbose: bool,
        /// Rename semantic states to friendlier identifiers.
        #[clap(long)]
        rename_states: bool,
        /// Print origins for each state.
        #[clap(long)]
        origins: bool,
    },

    /// Analyze a set of tests.
    AnalyzeBulk {
        #[clap(value_parser)]
        results: Vec<PathBuf>,
    },
}

#[derive(Serialize)]
struct TAJSONData {
    ta_bugs: usize,
    ta_entries: usize,
    total_ms: u128,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::ProcessTrace {
            pmem_len,
            detail_fences,
            include_unpersisted,
            trace,
            output,
        } => replay::process_trace(pmem_len, detail_fences, include_unpersisted, trace, output)?,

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
        } => pipeline::analyze(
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
        )?,

        Commands::ReadTrace {
            trace,
            vmlinux,
            skip,
            count,
            filter,
            lines,
            mut pmem,
            mut nvme,
        } => {
            if !pmem && !nvme {
                pmem = true;
                nvme = true;
            }
            let ta = TraceAnalyzer::new();
            ta.read_trace(trace, vmlinux, filter, lines, skip, count, pmem, nvme)?;
        }

        Commands::AnalyzeTrace {
            trace,
            output_dir,
            vmlinux,
            json,
            verbose,
        } => {
            let mut ta = TraceAnalyzer::new();
            if !json {
                println!("Analyzing Trace...");
            }
            let (ta_bugs, ta_entries) =
                ta.analyze_trace(trace, vmlinux, output_dir.clone(), verbose)?;

            let ta_data = TAJSONData {
                ta_bugs,
                ta_entries,
                total_ms: ta
                    .get_timing_end_trace_analysis()
                    .duration_since(ta.get_timing_start_trace_analysis())
                    .as_millis(),
            };

            if !json {
                println!(
                    "Found {} Trace Analysis Bugs out of {} entries in {}.",
                    ta_bugs,
                    ta_entries,
                    ta.get_timing_end_trace_analysis()
                        .duration_since(ta.get_timing_start_trace_analysis())
                        .mmss()
                );
                if let Some(p) = output_dir {
                    println!("Detailed report stored in {:?}", p);
                };
            } else {
                let serialized_json = serde_json::to_string(&ta_data).unwrap();
                println!("{}", serialized_json);
            }
        }

        Commands::AnalyzeResult {
            results,
            diff,
            verbose,
            rename_states,
            origins,
        } => {
            let mut ra = ResultAnalyzer::new(results)?;
            if rename_states {
                ra.rename_states()?;
            }
            let checkpoint_analysis = ra.analyze_checkpoints();
            let nt_analysis = ra.analyze_nt();
            ra.print_header();
            checkpoint_analysis.print(diff, verbose)?;
            println!();
            nt_analysis.print(verbose);
            if !nt_analysis.ok() {
                nt_analysis.write_result()?;
            }
            if origins {
                println!();
                ra.print_origins();
            }
        }

        Commands::AnalyzeBulk { results } => {
            let mut ok_sum = 0;
            let mut nt_sum = 0;
            let total = results.len();
            for results_path in results {
                let ra = match ResultAnalyzer::new(results_path.clone()) {
                    Ok(ra) => ra,
                    Err(_) => {
                        println!(
                            "{} {}",
                            &results_path
                                .file_name()
                                .map(|n| n.to_string_lossy())
                                .unwrap_or("?".into()),
                            "analysis error".bold().red()
                        );
                        continue;
                    }
                };
                let checkpoint_analysis = ra.analyze_checkpoints();
                println!(
                    "{} {} {}",
                    ra.test_name(),
                    if checkpoint_analysis.ok() {
                        ok_sum += 1;
                        "ok".green()
                    } else {
                        "fail".red()
                    },
                    if checkpoint_analysis.ok() && !ra.analyze_nt().ok() {
                        nt_sum += 1;
                        "NT-dependent states".yellow()
                    } else {
                        "".normal()
                    }
                );
            }
            println!();
            println!("{} tests ok, {} tests failed", ok_sum, total - ok_sum);
            println!("{} tests with NT-dependent states", nt_sum);
        }
    }
    Ok(())
}
