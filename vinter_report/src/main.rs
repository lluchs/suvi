use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use colored::Colorize;
use serde::Serialize;

use vinter_common::Mmss;

use vinter_report::ResultAnalyzer;
use vinter_report::TraceAnalyzer;

#[derive(Parser)]
#[clap(author, version, about, long_about = None)]
struct Cli {
    #[clap(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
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
