use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use suvi_common::config::CacheMode;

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
    }
    Ok(())
}
