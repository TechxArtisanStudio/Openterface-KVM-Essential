//! Structured verification report: individual [`Check`] entries grouped by
//! category, a pass/fail/skip [`Summary`] and a [`VerificationReport`] that
//! serializes to JSON for MCP tool results.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

/// Outcome of one verification check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Fail,
    Skip,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            CheckStatus::Pass => "pass",
            CheckStatus::Fail => "fail",
            CheckStatus::Skip => "skip",
        }
    }

    pub fn is_fail(self) -> bool {
        matches!(self, CheckStatus::Fail)
    }

    pub fn is_skip(self) -> bool {
        matches!(self, CheckStatus::Skip)
    }
}

/// One verification check with a stable `id` such as `protocol.wch`.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: String,
    pub category: String,
    pub title: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
}

impl Check {
    pub fn new(
        id: impl Into<String>,
        category: impl Into<String>,
        title: impl Into<String>,
        status: CheckStatus,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category: category.into(),
            title: title.into(),
            status,
            detail: detail.into(),
            evidence: None,
        }
    }

    pub fn pass(
        id: impl Into<String>,
        category: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(id, category, title, CheckStatus::Pass, detail)
    }

    pub fn fail(
        id: impl Into<String>,
        category: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(id, category, title, CheckStatus::Fail, detail)
    }

    pub fn skip(
        id: impl Into<String>,
        category: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::new(id, category, title, CheckStatus::Skip, detail)
    }

    pub fn with_evidence(mut self, evidence: Value) -> Self {
        self.evidence = Some(evidence);
        self
    }
}

/// Counts derived from a list of checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl Summary {
    pub fn from_checks(checks: &[Check]) -> Self {
        let mut summary = Self {
            total: checks.len(),
            ..Self::default()
        };
        for check in checks {
            match check.status {
                CheckStatus::Pass => summary.passed += 1,
                CheckStatus::Fail => summary.failed += 1,
                CheckStatus::Skip => summary.skipped += 1,
            }
        }
        summary
    }
}

/// Complete verification report returned by the MCP tools.
#[derive(Debug, Clone, Serialize)]
pub struct VerificationReport {
    /// True when no check failed (skipped checks do not fail the report).
    pub ok: bool,
    pub root: String,
    pub summary: Summary,
    pub checks: Vec<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<Value>,
}

impl VerificationReport {
    pub fn new(root: &Path, checks: Vec<Check>) -> Self {
        let summary = Summary::from_checks(&checks);
        Self {
            ok: summary.failed == 0,
            root: root.display().to_string(),
            summary,
            checks,
            tests: None,
            hardware: None,
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Human-readable rendering used by the CLI `--verify` mode.
pub fn render_text(report: &VerificationReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "firmware verification: {} ({} checks: {} passed, {} failed, {} skipped)\n",
        if report.ok { "PASS" } else { "FAIL" },
        report.summary.total,
        report.summary.passed,
        report.summary.failed,
        report.summary.skipped
    ));
    out.push_str(&format!("root: {}\n", report.root));
    for check in &report.checks {
        out.push_str(&format!(
            "[{}] {} ({}) - {}\n",
            check.status.label().to_uppercase(),
            check.id,
            check.category,
            check.detail
        ));
    }
    if let Some(tests) = &report.tests {
        out.push_str(&format!("tests: {tests}\n"));
    }
    if let Some(hardware) = &report.hardware {
        out.push_str(&format!("hardware: {hardware}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_counts_and_ok_flag_ignore_skips() {
        let checks = vec![
            Check::pass("a", "cat", "A", "ok"),
            Check::skip("b", "cat", "B", "not run"),
        ];
        let report = VerificationReport::new(Path::new("/tmp"), checks);
        assert!(report.ok);
        assert_eq!(
            report.summary,
            Summary {
                total: 2,
                passed: 1,
                failed: 0,
                skipped: 1
            }
        );
        let value = report.to_value();
        assert_eq!(value["ok"], Value::Bool(true));
        assert_eq!(value["checks"][1]["status"], Value::String("skip".into()));
        assert!(value.get("tests").is_none());
    }

    #[test]
    fn failed_check_marks_report_not_ok_and_renders_text() {
        let report = VerificationReport::new(
            Path::new("/repo"),
            vec![Check::fail("x.y", "sources", "Title", "missing")
                .with_evidence(serde_json::json!({"missing": ["sym"]}))],
        );
        assert!(!report.ok);
        assert_eq!(report.summary.failed, 1);
        let text = render_text(&report);
        assert!(text.starts_with("firmware verification: FAIL"));
        assert!(text.contains("[FAIL] x.y (sources) - missing"));
    }
}
