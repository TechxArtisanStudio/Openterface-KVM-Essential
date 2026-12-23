//! Minimal, dependency-free benchmark runner with explicit budgets.
//!
//! Every [`Case`] describes one workload with a fixed number of operations per
//! invocation. The runner warms it up, times several samples, computes the
//! median time per operation, counts heap allocations for one extra invocation
//! and compares both against the case's budgets.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::alloc_counter;

/// One benchmark case with its budgets and explanatory note.
pub struct Case {
    pub group: &'static str,
    pub name: &'static str,
    /// Human-readable description of the workload (printed with `--verbose`
    /// and under failing cases).
    pub workload: &'static str,
    /// Name of one operation, used as the `/unit` suffix in `TIME/OP`.
    pub unit: &'static str,
    /// Operations performed by one invocation of `run`.
    pub ops_per_run: u64,
    /// Maximum allowed median time per operation (`None` = informational).
    pub max_per_op: Option<Duration>,
    /// Maximum allowed allocated bytes per operation. `Some(0)` asserts that
    /// the path is allocation-free.
    pub max_alloc_bytes_per_op: Option<u64>,
    /// Upper bound on timed samples for expensive cases.
    pub sample_cap: Option<usize>,
    /// Why this case matters / what the budget is derived from.
    pub note: &'static str,
    run: Box<dyn FnMut()>,
}

impl Case {
    pub fn new(group: &'static str, name: &'static str, run: impl FnMut() + 'static) -> Self {
        Self {
            group,
            name,
            workload: "",
            unit: "op",
            ops_per_run: 1,
            max_per_op: None,
            max_alloc_bytes_per_op: None,
            sample_cap: None,
            note: "",
            run: Box::new(run),
        }
    }

    pub fn workload(mut self, workload: &'static str) -> Self {
        self.workload = workload;
        self
    }

    pub fn unit(mut self, unit: &'static str) -> Self {
        self.unit = unit;
        self
    }

    pub fn ops_per_run(mut self, ops: u64) -> Self {
        assert!(ops > 0, "ops_per_run must be positive");
        self.ops_per_run = ops;
        self
    }

    /// Budget given in milliseconds per operation.
    pub fn budget_ms(mut self, millis: f64) -> Self {
        self.max_per_op = Some(Duration::from_secs_f64(millis / 1000.0));
        self
    }

    /// Budget given in microseconds per operation.
    pub fn budget_us(mut self, micros: f64) -> Self {
        self.max_per_op = Some(Duration::from_secs_f64(micros / 1e6));
        self
    }

    /// Allowed heap allocation in bytes per operation (`0` = none).
    pub fn alloc_budget(mut self, bytes: u64) -> Self {
        self.max_alloc_bytes_per_op = Some(bytes);
        self
    }

    pub fn samples(mut self, cap: usize) -> Self {
        self.sample_cap = Some(cap.max(1));
        self
    }

    pub fn note(mut self, note: &'static str) -> Self {
        self.note = note;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Warn,
    Fail,
    Info,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
            Status::Info => "INFO",
        }
    }
}

/// Measured outcome of one case.
pub struct CaseResult {
    pub group: &'static str,
    pub name: &'static str,
    pub workload: &'static str,
    pub unit: &'static str,
    pub note: &'static str,
    pub median_per_op: Duration,
    pub best_per_op: Duration,
    pub ops_per_sec: f64,
    pub allocs_per_op: f64,
    pub alloc_bytes_per_op: f64,
    pub max_per_op: Option<Duration>,
    pub max_alloc_bytes_per_op: Option<u64>,
    pub status: Status,
    pub reasons: Vec<String>,
}

/// Command-line driven execution settings.
pub struct Options {
    pub filter: Option<String>,
    pub samples: usize,
    pub warmup: usize,
    pub verbose: bool,
    pub json: Option<String>,
    pub check: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            filter: None,
            samples: 7,
            warmup: 2,
            verbose: false,
            json: None,
            check: false,
        }
    }
}

/// Run every case matching the filter, print the report and return results.
pub fn execute(cases: Vec<Case>, options: &Options) -> Vec<CaseResult> {
    let filter = options
        .filter
        .as_ref()
        .map(|value| value.to_ascii_lowercase());
    let mut results = Vec::new();
    let mut header_printed = false;
    let mut printed_group = "";

    for mut case in cases {
        let id = format!("{}/{}", case.group, case.name);
        if let Some(filter) = &filter {
            if !id.to_ascii_lowercase().contains(filter) {
                continue;
            }
        }
        if !header_printed {
            print_header();
            header_printed = true;
        }
        if case.group != printed_group {
            println!("-- {} --", case.group);
            printed_group = case.group;
        }

        let samples = case
            .sample_cap
            .map(|cap| cap.min(options.samples))
            .unwrap_or(options.samples)
            .max(1);
        let warmup = options.warmup.min(if samples == 1 { 0 } else { 2 });

        for _ in 0..warmup {
            (case.run)();
        }

        let mut per_op_seconds = Vec::with_capacity(samples);
        for _ in 0..samples {
            let start = Instant::now();
            (case.run)();
            let elapsed = start.elapsed();
            per_op_seconds.push(elapsed.as_secs_f64() / case.ops_per_run as f64);
        }
        per_op_seconds.sort_by(f64::total_cmp);
        let median_secs = per_op_seconds[per_op_seconds.len() / 2];
        let best_secs = per_op_seconds[0];

        alloc_counter::reset();
        (case.run)();
        let (allocs, alloc_bytes) = alloc_counter::snapshot();
        let allocs_per_op = allocs as f64 / case.ops_per_run as f64;
        let alloc_bytes_per_op = alloc_bytes as f64 / case.ops_per_run as f64;

        let median = Duration::from_secs_f64(median_secs.max(0.0));
        let best = Duration::from_secs_f64(best_secs.max(0.0));
        let (status, reasons) = verdict(
            median,
            allocs_per_op,
            alloc_bytes_per_op,
            case.max_per_op,
            case.max_alloc_bytes_per_op,
        );

        let result = CaseResult {
            group: case.group,
            name: case.name,
            workload: case.workload,
            unit: case.unit,
            note: case.note,
            median_per_op: median,
            best_per_op: best,
            ops_per_sec: if median_secs > 0.0 {
                1.0 / median_secs
            } else {
                f64::INFINITY
            },
            allocs_per_op,
            alloc_bytes_per_op,
            max_per_op: case.max_per_op,
            max_alloc_bytes_per_op: case.max_alloc_bytes_per_op,
            status,
            reasons,
        };

        println!(
            "{:<42} {:>18} {:>11} {:>10} {:>11} {:>22} {:<5}",
            result.name,
            format!("{} /{}", format_time(result.median_per_op), result.unit),
            format_rate(result.ops_per_sec),
            format_count(result.allocs_per_op),
            format_bytes(result.alloc_bytes_per_op),
            format_budget(result.max_per_op, result.max_alloc_bytes_per_op),
            result.status.label(),
        );
        if options.verbose || matches!(result.status, Status::Fail | Status::Warn) {
            if !result.workload.is_empty() {
                println!("    workload: {}", result.workload);
            }
            for reason in &result.reasons {
                println!("    reason:   {reason}");
            }
            if !result.note.is_empty() {
                println!("    note:     {}", result.note);
            }
            println!("    best/op:  {}", format_time(result.best_per_op));
        }
        results.push(result);
    }

    print_summary(&results);
    if let Some(path) = &options.json {
        write_json(Path::new(path), options, &results);
    }
    results
}

fn verdict(
    median: Duration,
    allocs_per_op: f64,
    alloc_bytes_per_op: f64,
    max_per_op: Option<Duration>,
    max_alloc_bytes_per_op: Option<u64>,
) -> (Status, Vec<String>) {
    let mut status = if max_per_op.is_some() || max_alloc_bytes_per_op.is_some() {
        Status::Pass
    } else {
        Status::Info
    };
    let mut reasons = Vec::new();

    if let Some(limit) = max_per_op {
        let ratio = median.as_secs_f64() / limit.as_secs_f64();
        if median > limit {
            status = Status::Fail;
            reasons.push(format!(
                "time/op {} exceeds budget {} ({ratio:.2}x)",
                format_time(median),
                format_time(limit)
            ));
        } else if ratio > 0.8 {
            if status == Status::Pass {
                status = Status::Warn;
            }
            reasons.push(format!(
                "time/op {} uses {:.0}% of budget {}",
                format_time(median),
                ratio * 100.0,
                format_time(limit)
            ));
        }
    }

    if let Some(limit) = max_alloc_bytes_per_op {
        let over = if limit == 0 {
            alloc_bytes_per_op > 0.0
        } else {
            alloc_bytes_per_op > limit as f64
        };
        if over {
            status = Status::Fail;
            reasons.push(format!(
                "heap traffic {} allocs/op ({} /op) exceeds allocation budget {}",
                format_count(allocs_per_op),
                format_bytes(alloc_bytes_per_op),
                format_bytes(limit as f64)
            ));
        }
    }

    (status, reasons)
}

fn print_header() {
    println!(
        "{:<42} {:>18} {:>11} {:>10} {:>11} {:>22} {:<5}",
        "CASE", "TIME/OP", "OPS/S", "ALLOCS/OP", "ALLOC/OP", "BUDGET", "STATUS"
    );
}

fn print_summary(results: &[CaseResult]) {
    let pass = results
        .iter()
        .filter(|result| result.status == Status::Pass)
        .count();
    let warn = results
        .iter()
        .filter(|result| result.status == Status::Warn)
        .count();
    let fail = results
        .iter()
        .filter(|result| result.status == Status::Fail)
        .count();
    let info = results
        .iter()
        .filter(|result| result.status == Status::Info)
        .count();

    println!();
    println!(
        "Summary: {} cases - {pass} pass, {warn} warn, {fail} fail, {info} info",
        results.len()
    );
    if warn + fail == 0 {
        return;
    }

    println!();
    println!("Violations and budgets under pressure:");
    for result in results {
        if matches!(result.status, Status::Fail | Status::Warn) {
            println!(
                "  {} [{}/{}] {}",
                result.status.label(),
                result.group,
                result.name,
                result
                    .reasons
                    .first()
                    .map(String::as_str)
                    .unwrap_or_default()
            );
            if !result.note.is_empty() {
                println!("      {}", result.note);
            }
        }
    }
}

fn write_json(path: &Path, options: &Options, results: &[CaseResult]) {
    let generated = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let payload = json!({
        "generated_at_unix_ms": generated,
        "profile": if cfg!(debug_assertions) { "debug-assertions" } else { "release" },
        "samples": options.samples,
        "filter": options.filter,
        "results": results.iter().map(|result| json!({
            "group": result.group,
            "name": result.name,
            "workload": result.workload,
            "unit": result.unit,
            "median_ns_per_op": result.median_per_op.as_nanos() as u64,
            "best_ns_per_op": result.best_per_op.as_nanos() as u64,
            "ops_per_sec": result.ops_per_sec,
            "allocs_per_op": result.allocs_per_op,
            "alloc_bytes_per_op": result.alloc_bytes_per_op,
            "max_ns_per_op": result.max_per_op.map(|limit| limit.as_nanos() as u64),
            "max_alloc_bytes_per_op": result.max_alloc_bytes_per_op,
            "status": result.status.label(),
            "reasons": result.reasons,
            "note": result.note,
        })).collect::<Vec<_>>(),
    });
    match fs::write(
        path,
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    ) {
        Ok(()) => println!("Wrote machine-readable results to {}", path.display()),
        Err(error) => eprintln!("Could not write {}: {error}", path.display()),
    }
}

pub fn format_time(duration: Duration) -> String {
    let nanos = duration.as_secs_f64() * 1e9;
    if nanos >= 1e9 {
        format!("{:.2} s", nanos / 1e9)
    } else if nanos >= 1e6 {
        format!("{:.2} ms", nanos / 1e6)
    } else if nanos >= 1e3 {
        format!("{:.1} us", nanos / 1e3)
    } else {
        format!("{nanos:.1} ns")
    }
}

fn format_rate(rate: f64) -> String {
    if !rate.is_finite() {
        return "-".to_string();
    }
    if rate >= 1e9 {
        format!("{:.2} G/s", rate / 1e9)
    } else if rate >= 1e6 {
        format!("{:.2} M/s", rate / 1e6)
    } else if rate >= 1e3 {
        format!("{:.2} k/s", rate / 1e3)
    } else {
        format!("{rate:.1} /s")
    }
}

fn format_count(count: f64) -> String {
    if count == 0.0 {
        "0".to_string()
    } else if count >= 100.0 {
        format!("{count:.0}")
    } else if count >= 10.0 {
        format!("{count:.1}")
    } else {
        format!("{count:.2}")
    }
}

pub fn format_bytes(bytes: f64) -> String {
    if bytes >= 1e9 {
        format!("{:.2} GB", bytes / 1e9)
    } else if bytes >= 1e6 {
        format!("{:.2} MB", bytes / 1e6)
    } else if bytes >= 1e3 {
        format!("{:.1} KB", bytes / 1e3)
    } else {
        format!("{bytes:.0} B")
    }
}

fn format_budget(time: Option<Duration>, alloc: Option<u64>) -> String {
    match (time, alloc) {
        (Some(time), Some(alloc)) => {
            format!(
                "{} + {} alloc",
                format_time(time),
                format_bytes(alloc as f64)
            )
        }
        (Some(time), None) => format_time(time),
        (None, Some(alloc)) => format!("{} alloc", format_bytes(alloc as f64)),
        (None, None) => "-".to_string(),
    }
}
