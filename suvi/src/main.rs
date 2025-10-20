use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use colored::Colorize;
use serde::Serialize;
use suvi_common::{
    config::{CacheMode, Heuristic},
    Mmss,
};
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
    /// Run Suvi's analysis pipeline.
    Run {
        /// Path to VM definition YAML
        #[clap(value_parser)]
        vm_config: PathBuf,

        /// Path to test definition YAML.
        /// Pass multiple tests for parallel analysis.
        #[clap(value_parser)]
        test_config: Vec<PathBuf>,

        /// Path to output directory. Default "."
        #[clap(long, value_parser)]
        output_dir: Option<PathBuf>,

        /// Number of threads for analyzing multiple tests in parallel.
        #[clap(short, long)]
        threads: Option<usize>,

        /// Output directory for code coverage information
        #[clap(long, hide = true)]
        cov_dir: Option<PathBuf>,

        /// Generator heuristic used to generate crash images.
        #[clap(long, ignore_case = true, default_value_t = Heuristic::Reads)]
        heuristic: Heuristic,

        /// Simulate volatile or persistent (eADR) caches?
        #[clap(long, ignore_case = true, default_value_t = CacheMode::Volatile)]
        cache_mode: CacheMode,

        /// Select the tracer.
        #[clap(long, ignore_case = true, default_value_t = pipeline::Tracer::Panda)]
        tracer: pipeline::Tracer,

        /// Write JSON output to this path.
        #[clap(short, long)]
        json: Option<PathBuf>,

        /// Detect more warnings during analysis.
        #[clap(long)]
        additional_warnings: bool,

        /// Show verbose output
        #[clap(short, long)]
        verbose: bool,

        /// Record kernel stack traces with each trace entry
        #[clap(short, long)]
        kernel_stacktrace: bool,

        /// Only run the trace generation step.
        #[clap(long)]
        trace: bool,

        /// Only run the crash image generation step.
        #[clap(long)]
        crash_image: bool,

        /// Only run the semantic state extraction step.
        #[clap(long)]
        semantic_state: bool,
    },

    /// Analyze a test pipeline result.
    AnalyzeResult {
        /// Path to the test result directory
        #[clap(value_parser)]
        results: PathBuf,

        /// Print state diffs for inatomic operations
        #[clap(long)]
        diff: bool,

        /// Enable extra output
        #[clap(short, long)]
        verbose: bool,

        /// Rename semantic states to friendlier identifiers
        #[clap(long)]
        rename_states: bool,

        /// Print origins for each state
        #[clap(long)]
        origins: bool,
    },

    /// Analyze a set of tests.
    AnalyzeBulk {
        /// Paths to test result directories.
        #[clap(value_parser)]
        results: Vec<PathBuf>,
    },

    /// Replay a trace and write the resulting PM contents to a file.
    ReplayTrace {
        /// size of PMEM area
        #[clap(long)]
        pmem_len: usize,

        /// print state at these fences
        #[clap(long)]
        detail_fences: Vec<usize>,

        /// include unpersisted lines in output
        #[clap(long)]
        include_unpersisted: bool,

        /// trace file to process
        #[clap(value_parser)]
        trace: PathBuf,

        /// output file for PMEM contents
        #[clap(value_parser)]
        output: Option<PathBuf>,
    },

    /// Read a binary trace file and print a textual representation.
    ReadTrace {
        /// Trace file to process
        #[clap(value_parser)]
        trace: PathBuf,

        /// `vmlinux` file to resolve kernel symbols
        #[clap(long, value_parser)]
        vmlinux: Option<PathBuf>,

        /// How many entries to skip
        #[clap(long)]
        skip: Option<usize>,

        /// How many entries to show after start (does not account for filter)
        #[clap(long)]
        count: Option<usize>,

        /// Comma seperated list of entries to filter. Options: all,read,write,fence,clflush,clflushopt,clwb,wbinvd,(flush, to enable all flushes),hypercall
        #[clap(long)]
        filter: Option<String>,

        /// Filter entries that access these lines
        #[clap(long)]
        lines: Vec<usize>,

        /// Print only PM entries
        #[clap(long)]
        pm: bool,

        /// Print only NVME entries
        #[clap(long)]
        nvme: bool,
    },

    /// Analyze a trace for potential bugs.
    AnalyzeTrace {
        /// Trace file to process
        #[clap(value_parser)]
        trace: PathBuf,

        /// Path to output directory. Default STDOUT
        #[clap(long, value_parser)]
        output_dir: Option<PathBuf>,

        /// `vmlinux` file to resolve kernel symbols
        #[clap(long, value_parser)]
        vmlinux: Option<PathBuf>,

        /// Output JSON
        #[clap(short, long)]
        json: bool,

        /// Verbose output with more information for each trace entry
        #[clap(short, long)]
        verbose: bool,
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
        Commands::ReplayTrace {
            pmem_len,
            detail_fences,
            include_unpersisted,
            trace,
            output,
        } => replay::process_trace(pmem_len, detail_fences, include_unpersisted, trace, output)?,

        Commands::Run {
            vm_config,
            test_config,
            output_dir,
            threads,
            cov_dir,
            heuristic,
            cache_mode,
            json,
            verbose,
            additional_warnings,
            kernel_stacktrace,
            trace,
            crash_image,
            semantic_state,
            tracer,
        } => pipeline::analyze(
            vm_config,
            test_config,
            output_dir,
            threads,
            cov_dir,
            heuristic,
            cache_mode,
            json,
            verbose,
            additional_warnings,
            kernel_stacktrace,
            trace,
            crash_image,
            semantic_state,
            tracer,
        )?,

        Commands::ReadTrace {
            trace,
            vmlinux,
            skip,
            count,
            filter,
            lines,
            mut pm,
            mut nvme,
        } => {
            if !pm && !nvme {
                pm = true;
                nvme = true;
            }
            let ta = TraceAnalyzer::new();
            ta.read_trace(trace, vmlinux, filter, lines, skip, count, pm, nvme)?;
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
