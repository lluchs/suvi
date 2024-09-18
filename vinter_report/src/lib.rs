mod trace_analyzer;
pub use trace_analyzer::TraceAnalyzer;
mod result_analyzer;
pub use result_analyzer::ResultAnalyzer;
mod stacktrace;

pub const CACHELINE_SIZE: usize = 64;
