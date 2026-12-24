//! Run `cargo test` for the firmware modules and parse the test summary.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

/// Maximum characters of command output kept in [`TestRun::output_tail`].
pub const OUTPUT_TAIL_CHARS: usize = 4000;

/// Default cargo test name filter: matches every `firmware::*` test.
pub const DEFAULT_FILTER: &str = "firmware";

/// Parsed `test result:` lines from cargo test output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TestSummary {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
    pub measured: u32,
    pub filtered_out: u32,
}

/// Outcome of one `cargo test` invocation.
#[derive(Debug, Clone, Serialize)]
pub struct TestRun {
    pub ok: bool,
    pub command: Vec<String>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub summary: Option<TestSummary>,
    pub duration_ms: u64,
    pub output_tail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl TestRun {
    /// Human-readable one-line summary for check details.
    pub fn describe(&self) -> String {
        let filter = self.command.last().cloned().unwrap_or_default();
        if let Some(error) = &self.error {
            return format!("cargo test failed to start: {error}");
        }
        if self.timed_out {
            return format!("cargo test timed out after {} ms", self.duration_ms);
        }
        match &self.summary {
            Some(summary) => format!(
                "filter '{filter}': {} passed, {} failed, {} ignored (exit {}, {} ms)",
                summary.passed,
                summary.failed,
                summary.ignored,
                self.exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                self.duration_ms
            ),
            None => format!(
                "cargo test produced no test summary (exit {}, {} ms)",
                self.exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                self.duration_ms
            ),
        }
    }
}

fn add_count(part: &str, summary: &mut TestSummary) -> bool {
    let mut tokens = part.split_whitespace();
    let (Some(count), Some(label)) = (tokens.next(), tokens.next()) else {
        return false;
    };
    let Ok(count) = count.parse::<u32>() else {
        return false;
    };
    match label {
        "passed" => summary.passed += count,
        "failed" => summary.failed += count,
        "ignored" => summary.ignored += count,
        "measured" => summary.measured += count,
        "filtered" => summary.filtered_out += count,
        _ => return false,
    }
    true
}

/// Parse and sum every `test result:` line in cargo test output.
///
/// Handles both `test result: ok. ...` and `test result: FAILED. ...` lines,
/// including the split form where `filtered out` spans two whitespace tokens.
pub fn parse_test_summary(output: &str) -> Option<TestSummary> {
    let mut summary = TestSummary::default();
    let mut found = false;
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("test result:") else {
            continue;
        };
        found = true;
        // Drop the `ok.` / `FAILED.` status token before the counts.
        let counts = rest
            .split_once('.')
            .map(|(_, counts)| counts)
            .unwrap_or(rest);
        for part in counts.split(';') {
            let _ = add_count(part.trim(), &mut summary);
        }
    }
    found.then_some(summary)
}

fn tail_chars(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_string();
    }
    text.chars().skip(total - limit).collect()
}

fn collect_output<R: Read + Send + 'static>(mut reader: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = reader.read_to_end(&mut buffer);
        buffer
    })
}

/// Run `cargo test -p openterface-kvm-essential-app --bin openterface-kvm-essential <filter>`
/// under `root`, enforcing `timeout`.
pub fn run_cargo_tests(root: &Path, filter: &str, timeout: Duration) -> TestRun {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let args = vec![
        "test".to_string(),
        "-p".to_string(),
        "openterface-kvm-essential-app".to_string(),
        "--bin".to_string(),
        "openterface-kvm-essential".to_string(),
        filter.to_string(),
    ];
    let mut command = vec![cargo.to_string_lossy().to_string()];
    command.extend(args.iter().cloned());
    let start = Instant::now();
    let mut run = TestRun {
        ok: false,
        command: command.clone(),
        exit_code: None,
        timed_out: false,
        summary: None,
        duration_ms: 0,
        output_tail: String::new(),
        error: None,
    };
    let child = Command::new(&cargo)
        .args(&args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            run.duration_ms = start.elapsed().as_millis() as u64;
            run.error = Some(error.to_string());
            return run;
        }
    };
    let stdout_reader = child.stdout.take().map(collect_output);
    let stderr_reader = child.stderr.take().map(collect_output);
    let deadline = start + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let status = child.wait().ok();
                    run.timed_out = true;
                    break status;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                run.error = Some(format!("wait failed: {error}"));
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let mut output = String::from_utf8_lossy(&stdout).into_owned();
    if !stderr.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&String::from_utf8_lossy(&stderr));
    }
    run.exit_code = status.and_then(|status| status.code());
    run.summary = parse_test_summary(&output);
    let succeeded = status.is_some_and(|status| status.success());
    run.ok = !run.timed_out
        && run.error.is_none()
        && succeeded
        && run
            .summary
            .is_some_and(|summary| summary.failed == 0 && summary.passed > 0);
    run.duration_ms = start.elapsed().as_millis() as u64;
    run.output_tail = tail_chars(&output, OUTPUT_TAIL_CHARS);
    run
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ok_and_failed_summary_lines() {
        let output = "\
running 32 tests
test a ... ok
test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s
";
        let summary = parse_test_summary(output).expect("summary");
        assert_eq!(
            summary,
            TestSummary {
                passed: 12,
                failed: 0,
                ignored: 1,
                measured: 0,
                filtered_out: 3
            }
        );

        let failed = parse_test_summary(
            "test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s",
        )
        .unwrap();
        assert_eq!(failed.passed, 2);
        assert_eq!(failed.failed, 1);
        assert!(parse_test_summary("running 0 tests\nno results").is_none());
    }

    #[test]
    fn tail_truncates_on_char_boundaries() {
        assert_eq!(tail_chars("hello", 10), "hello");
        assert_eq!(tail_chars("hello", 3), "llo");
        assert_eq!(tail_chars("中文测试", 2), "测试");
    }
}
