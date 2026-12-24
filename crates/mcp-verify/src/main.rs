//! `openterface-mcp-verify`: MCP stdio verification service for the firmware
//! flashing tool, with a one-shot `--verify` CLI mode for scripts and CI.

use std::process::ExitCode;

const HELP: &str = "\
openterface-mcp-verify - MCP verification service for the firmware flashing tool

USAGE:
    openterface-mcp-verify [--stdio] [--root <path>]
    openterface-mcp-verify --verify [--json] [--root <path>] [--tests] [--probe]
                           [--filter <name>] [--timeout-secs <n>]
    openterface-mcp-verify --help
    openterface-mcp-verify --version

MODES:
    (default) / --stdio   Serve MCP over stdin/stdout (newline-delimited JSON-RPC).
                          stdout carries protocol frames only; diagnostics go to stderr.
    --verify              Run the firmware completeness audit once and exit
                          (0 when every check passed, 1 when any check failed).

OPTIONS:
    --root <path>         Repository root (default: workspace root at build time)
    --json                JSON output for --verify
    --tests               With --verify: also run cargo test for the firmware modules
    --probe               With --verify: also probe attached hardware (read-only)
    --filter <name>       cargo test filter for --tests / run_firmware_tests (default: firmware)
    --timeout-secs <n>    cargo test timeout in seconds (default: 300, max: 1800)
    -h, --help            Print this help
    -V, --version         Print version

MCP TOOLS:
    verify_firmware_completeness  full static audit (+ optional cargo tests / hardware probe)
    probe_firmware_device         read-only hardware chip and firmware version probe
    check_firmware_locales        13-language burn.* catalog audit
    run_firmware_tests            cargo test with parsed pass/fail summary
";

#[cfg(debug_assertions)]
mod cli {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::Duration;

    use openterface_kvm_essential_mcp_verify::checks::{
        self, VerifyOptions, DEFAULT_TEST_FILTER, DEFAULT_TEST_TIMEOUT_SECS, MAX_TEST_TIMEOUT_SECS,
    };
    use openterface_kvm_essential_mcp_verify::report::render_text;
    use openterface_kvm_essential_mcp_verify::{build_server, verify_firmware_completeness};

    use super::HELP;

    /// Parsed CLI action.
    #[derive(Debug)]
    pub enum Action {
        Help,
        Version,
        Stdio { root: PathBuf },
        Verify { options: VerifyOptions, json: bool },
    }

    fn parse_path(flag: &str, value: Option<&String>) -> Result<PathBuf, String> {
        match value {
            Some(value) if !value.trim().is_empty() => Ok(PathBuf::from(value)),
            Some(_) => Err(format!("{flag} requires a non-empty path")),
            None => Err(format!("{flag} requires a path")),
        }
    }

    /// Parse command-line arguments (without argv[0]).
    pub fn parse_args(args: &[String]) -> Result<Action, String> {
        let mut stdio = false;
        let mut verify = false;
        let mut json = false;
        let mut run_tests = false;
        let mut probe = false;
        let mut root: Option<PathBuf> = None;
        let mut filter: Option<String> = None;
        let mut timeout_secs = DEFAULT_TEST_TIMEOUT_SECS;
        let mut timeout_given = false;
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-h" | "--help" => return Ok(Action::Help),
                "-V" | "--version" => return Ok(Action::Version),
                "--stdio" => stdio = true,
                "--verify" => verify = true,
                "--json" => json = true,
                "--tests" => run_tests = true,
                "--probe" => probe = true,
                "--root" => root = Some(parse_path("--root", iter.next())?),
                "--filter" => match iter.next() {
                    Some(value) if !value.trim().is_empty() => {
                        filter = Some(value.trim().to_string())
                    }
                    Some(_) => return Err("--filter requires a non-empty test name filter".into()),
                    None => return Err("--filter requires a test name filter".into()),
                },
                "--timeout-secs" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--timeout-secs requires a number".to_string())?;
                    let parsed = value.parse::<u64>().map_err(|_| {
                        format!("--timeout-secs expects a non-negative integer, got '{value}'")
                    })?;
                    if parsed == 0 || parsed > MAX_TEST_TIMEOUT_SECS {
                        return Err(format!(
                            "--timeout-secs must be between 1 and {MAX_TEST_TIMEOUT_SECS}"
                        ));
                    }
                    timeout_secs = parsed;
                    timeout_given = true;
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        if stdio && verify {
            return Err("--stdio and --verify are mutually exclusive".into());
        }
        let verify_only = json || run_tests || probe || filter.is_some() || timeout_given;
        if !verify && verify_only {
            return Err(
                "--json/--tests/--probe/--filter/--timeout-secs only apply to --verify".into(),
            );
        }
        if verify {
            let mut options = VerifyOptions::new(root.unwrap_or_else(checks::default_repo_root));
            options.run_tests = run_tests;
            options.test_filter = filter.unwrap_or_else(|| DEFAULT_TEST_FILTER.to_string());
            options.test_timeout = Duration::from_secs(timeout_secs);
            options.probe_hardware = probe;
            return Ok(Action::Verify { options, json });
        }
        let root = root.unwrap_or_else(checks::default_repo_root);
        Ok(Action::Stdio { root })
    }

    pub fn run(args: &[String]) -> ExitCode {
        let action = match parse_args(args) {
            Ok(action) => action,
            Err(error) => {
                eprintln!("{error}\n\n{HELP}");
                return ExitCode::from(2);
            }
        };
        match action {
            Action::Help => {
                println!("{HELP}");
                ExitCode::SUCCESS
            }
            Action::Version => {
                println!("openterface-mcp-verify {}", env!("CARGO_PKG_VERSION"));
                ExitCode::SUCCESS
            }
            Action::Stdio { root } => {
                if !root.is_dir() {
                    eprintln!("root is not a directory: {}", root.display());
                    return ExitCode::from(2);
                }
                let mut server = build_server(root);
                match openterface_kvm_essential_mcp::transport::stdio::run_stdio(&mut server) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => {
                        eprintln!("mcp-verify: stdio transport failed: {error}");
                        ExitCode::from(1)
                    }
                }
            }
            Action::Verify { options, json } => {
                if !options.root.is_dir() {
                    eprintln!("root is not a directory: {}", options.root.display());
                    return ExitCode::from(2);
                }
                let report = verify_firmware_completeness(&options);
                if json {
                    match serde_json::to_string_pretty(&report) {
                        Ok(text) => println!("{text}"),
                        Err(error) => {
                            eprintln!("failed to serialize report: {error}");
                            return ExitCode::from(1);
                        }
                    }
                } else {
                    print!("{}", render_text(&report));
                }
                if report.ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn args(items: &[&str]) -> Vec<String> {
            items.iter().map(|item| item.to_string()).collect()
        }

        #[test]
        fn defaults_to_stdio_with_workspace_root() {
            let action = parse_args(&[]).unwrap();
            match action {
                Action::Stdio { root } => assert_eq!(root, checks::default_repo_root()),
                other => panic!("unexpected action: {other:?}"),
            }
            match parse_args(&args(&["--stdio"])).unwrap() {
                Action::Stdio { root } => assert_eq!(root, checks::default_repo_root()),
                other => panic!("unexpected action: {other:?}"),
            }
            assert!(matches!(
                parse_args(&args(&["--help"])).unwrap(),
                Action::Help
            ));
            assert!(matches!(
                parse_args(&args(&["-V"])).unwrap(),
                Action::Version
            ));
        }

        #[test]
        fn verify_flags_build_options() {
            let action = parse_args(&args(&[
                "--verify",
                "--json",
                "--tests",
                "--probe",
                "--root",
                "/tmp",
                "--filter",
                "firmware::wch",
                "--timeout-secs",
                "42",
            ]))
            .unwrap();
            match action {
                Action::Verify { options, json } => {
                    assert!(json);
                    assert_eq!(options.root, PathBuf::from("/tmp"));
                    assert!(options.run_tests);
                    assert!(options.probe_hardware);
                    assert_eq!(options.test_filter, "firmware::wch");
                    assert_eq!(options.test_timeout, Duration::from_secs(42));
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        #[test]
        fn rejects_conflicts_and_bad_values() {
            for bad in [
                args(&["--stdio", "--verify"]),
                args(&["--json"]),
                args(&["--tests"]),
                args(&["--probe"]),
                args(&["--filter", "x"]),
                args(&["--timeout-secs", "5"]),
                args(&["--timeout-secs", "0"]),
                args(&["--timeout-secs", "99999"]),
                args(&["--timeout-secs", "abc"]),
                args(&["--root"]),
                args(&["--root", "  "]),
                args(&["--verify", "--filter", ""]),
                args(&["--unknown"]),
            ] {
                assert!(parse_args(&bad).is_err(), "expected error for {bad:?}");
            }
            let verify = parse_args(&args(&["--verify"])).unwrap();
            match verify {
                Action::Verify { options, json } => {
                    assert!(!json);
                    assert!(!options.run_tests);
                    assert!(!options.probe_hardware);
                    assert_eq!(options.test_filter, "firmware");
                    assert_eq!(
                        options.test_timeout,
                        Duration::from_secs(DEFAULT_TEST_TIMEOUT_SECS)
                    );
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
    }
}

#[cfg(debug_assertions)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    cli::run(&args)
}

#[cfg(not(debug_assertions))]
fn main() -> ExitCode {
    eprintln!(
        "openterface-mcp-verify is a debug-only MCP verification service; rebuild with the dev profile"
    );
    ExitCode::from(2)
}
