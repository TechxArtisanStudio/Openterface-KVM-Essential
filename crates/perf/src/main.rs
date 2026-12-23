//! Openterface KVM Essential performance test suite.
//!
//! Measures the latency-critical paths of the KVM host against explicit
//! budgets derived from the real-time requirements (60 Hz preview frames,
//! 10 ms audio chunks, per-event input routing, serial protocol framing) and
//! reports heap traffic via a counting global allocator.
//!
//! Run the main suites in release:
//!
//! ```text
//! cargo run --release -p openterface-kvm-essential-perf
//! ```
//!
//! MCP is a debug-only crate (`#![cfg(debug_assertions)]`), so its benchmarks
//! require the `mcp` feature together with the `perf` profile (release
//! optimisations + debug assertions):
//!
//! ```text
//! cargo run --profile perf -p openterface-kvm-essential-perf --features mcp -- --filter mcp
//! ```

mod alloc_counter;
mod harness;
mod suites;

use std::process::ExitCode;

use harness::{Options, Status};

#[global_allocator]
static GLOBAL: alloc_counter::CountingAlloc = alloc_counter::CountingAlloc;

const USAGE: &str = "\
Usage: openterface-kvm-essential-perf [OPTIONS]

Options:
  --filter <text>   Only run cases whose group/name contains <text>
  --quick           Fewer timed samples (3) for a fast pass
  --samples <n>     Timed samples per case (default 7)
  --verbose         Print the workload, note and best time under every case
  --json <path>     Write machine-readable results to <path>
  --check           Exit with status 1 if any budget is violated
  -h, --help        Show this help";

fn main() -> ExitCode {
    let options = match parse_args() {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("error: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    println!("Openterface KVM Essential - performance suite");
    if cfg!(all(debug_assertions, feature = "mcp")) {
        println!(
            "profile: debug-assertions (MCP suite enabled; timings include bounds/overflow checks)"
        );
    } else if cfg!(debug_assertions) {
        println!(
            "profile: debug-assertions (MCP suite disabled; run --profile perf --features mcp -- --filter mcp)"
        );
    } else {
        println!(
            "profile: release (MCP suite compiled out; run --profile perf --features mcp -- --filter mcp to include it)"
        );
    }
    println!(
        "samples: {}, warmup: {}, filter: {}",
        options.samples,
        options.warmup,
        options.filter.as_deref().unwrap_or("all")
    );

    let results = harness::execute(suites::all(), &options);
    let failed = results.iter().any(|result| result.status == Status::Fail);

    if options.check && failed {
        eprintln!("\n--check: at least one performance budget was violated");
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn parse_args() -> Result<Option<Options>, String> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--quick" => {
                options.samples = 3;
                options.warmup = 1;
            }
            "--verbose" => options.verbose = true,
            "--check" => options.check = true,
            "--filter" => {
                options.filter = Some(args.next().ok_or("--filter requires a value")?);
            }
            "--samples" => {
                let value = args.next().ok_or("--samples requires a value")?;
                let samples: usize = value
                    .parse()
                    .map_err(|_| format!("invalid --samples value '{value}'"))?;
                if samples == 0 {
                    return Err("--samples must be at least 1".to_string());
                }
                options.samples = samples;
            }
            "--json" => {
                options.json = Some(args.next().ok_or("--json requires a path")?);
            }
            other => {
                if let Some(value) = other.strip_prefix("--filter=") {
                    options.filter = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--samples=") {
                    let samples: usize = value
                        .parse()
                        .map_err(|_| format!("invalid --samples value '{value}'"))?;
                    if samples == 0 {
                        return Err("--samples must be at least 1".to_string());
                    }
                    options.samples = samples;
                } else if let Some(value) = other.strip_prefix("--json=") {
                    options.json = Some(value.to_string());
                } else {
                    return Err(format!("unknown argument '{other}'"));
                }
            }
        }
    }
    Ok(Some(options))
}
