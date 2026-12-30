use crate::{Tool, ToolError, ToolResult};
use async_trait::async_trait;
use serde_json::{json, Value};

const GENERIC: &[&str] = &[
    "exit status 1",
    "job failed",
    "command failed",
    "script_failure",
    "cleanup_file_variables",
    "cleanup",
    "process exited",
];

const HARD_SIGNALS: &[&str] = &[
    "error:",
    "error ",
    "failed:",
    "gate failed",
    "panic",
    "assertion failed",
    "assert ",
    "timed out",
    "timeout waiting",
    "permission denied",
    "connection refused",
    "cannot ",
    "unexpected ",
    "fatal:",
    "fatal ",
];

const SOFT_LINT_MARKERS: &[&str] = &[
    "(errcheck)",
    "(staticcheck)",
    "(gosec)",
    "(ineffassign)",
    "(unused)",
    "(govet)",
    "(typecheck)",
    "golangci-lint",
    "error return value of",
    "is not checked",
    "is deprecated:",
    "could remove embedded field",
    "sa1019:",
    "sa1000:",
    "qf1008:",
    "warning: golangci-lint reported issues",
    "this diagnostic run is warning-only",
    "go_lint_enforce=false",
];

pub fn analyze_failure_text(text: &str, context_lines: usize) -> Value {
    let clean = strip_ansi(text);
    let lint_warning_only = is_lint_warning_only(&clean);
    let lines: Vec<String> = clean
        .lines()
        .map(clean_ci_line)
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty() && !is_ci_noise_line(line))
        .collect();

    let is_soft_lint = |line: &str| -> bool {
        let lower = line.to_ascii_lowercase();
        SOFT_LINT_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
            || looks_like_linter_finding(&lower)
    };

    let is_hard = |line: &str| -> bool {
        let lower = line.to_ascii_lowercase();
        if is_generic_line(&lower) {
            return false;
        }
        if is_success_evidence(&lower) {
            return false;
        }
        if is_soft_lint(line) {
            return false;
        }
        if is_config_assignment(line, &lower) {
            return false;
        }
        HARD_SIGNALS.iter().any(|signal| lower.contains(signal))
            || lower.contains("cve-") && lower.contains("gate")
            || lower.contains("vulnerability") && lower.contains("gate")
            || lower.contains("trivy") && (lower.contains("failed") || lower.contains("gate"))
            || lower.contains("fail:")
            || lower.starts_with("fail ")
    };

    // Prefer summary / gate / hard script errors. Soft lint inventory is never preferred.
    let is_preferred = |line: &str| -> bool {
        let lower = line.to_ascii_lowercase();
        is_hard(line)
            && (lower.contains("gate failed")
                || lower.contains("policy gate")
                || lower.contains("error:")
                || lower.contains("unexpected ")
                || lower.contains("timed out")
                || lower.contains("timeout waiting")
                || lower.contains("permission denied")
                || lower.contains("panic")
                || (lower.contains("failed") && !lower.contains("cve-") && !is_soft_lint(line)))
    };

    // CI jobs with `set -e` usually die on the last hard failure. Prefer that over early
    // warning-only lint noise (errcheck / staticcheck when GO_LINT_ENFORCE=false).
    let preferred_last = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(_, line)| is_preferred(line))
        .map(|(index, _)| index);

    let hard_last = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(_, line)| is_hard(line))
        .map(|(index, _)| index);

    // Fall back to first hard only when no preferred/hard-last exists; still skip soft lint
    // when the job explicitly ran lint as warning-only.
    let soft_allowed = !lint_warning_only;
    let soft_first = if soft_allowed {
        lines.iter().position(|line| {
            let lower = line.to_ascii_lowercase();
            !is_generic_line(&lower)
                && !is_success_evidence(&lower)
                && !is_config_assignment(line, &lower)
                && is_soft_lint(line)
                && (lower.contains("error") || lower.contains("failed"))
        })
    } else {
        None
    };

    let actionable = preferred_last.or(hard_last).or(soft_first);

    match actionable {
        Some(index) => {
            let start = index.saturating_sub(context_lines);
            let end = (index + context_lines + 1).min(lines.len());
            json!({
                "status":"root_cause_candidate",
                "first_meaningful_error":lines[index],
                "context":lines[start..end],
                "confidence": if preferred_last == Some(index) { "high" } else { "medium" },
                "generic_wrapper_suppressed": lines.iter().any(|line| {
                    let lower = line.to_ascii_lowercase();
                    GENERIC.iter().any(|generic| lower.contains(generic))
                }),
                "lint_warning_only": lint_warning_only,
            })
        }
        None => json!({
            "status":"inconclusive",
            "first_meaningful_error":Value::Null,
            "context":lines.iter().rev().take(context_lines.max(1)).cloned().collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>(),
            "missing_evidence":"No actionable failure preceded the generic wrapper. Inspect the complete log, artifact, stack trace, or failing command output.",
            "confidence":"low",
            "lint_warning_only": lint_warning_only,
        }),
    }
}

fn is_lint_warning_only(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("go_lint_enforce=false")
        || lower.contains("this diagnostic run is warning-only")
        || lower.contains("golangci-lint reported issues, but this diagnostic run is warning-only")
}

fn looks_like_linter_finding(lower: &str) -> bool {
    // path.go:12:3: message (linter)  OR  path.go:12:3: SAxxxx:
    let has_file_loc = lower.contains(".go:")
        && lower
            .chars()
            .filter(|c| *c == ':')
            .count()
            >= 2;
    let has_linter_tag = lower.contains('(')
        && lower.contains(')')
        && (lower.contains("check")
            || lower.contains("static")
            || lower.contains("lint")
            || lower.contains("vet")
            || lower.contains("sec")
            || lower.contains("unused")
            || lower.contains(" ineff"));
    let has_staticcheck_code = lower.contains("sa10")
        || lower.contains("qf10")
        || lower.contains("st10");
    (has_file_loc && (has_linter_tag || has_staticcheck_code))
        || (has_file_loc && lower.contains("is not checked"))
        || (has_file_loc && lower.contains("error return value"))
}

fn is_generic_line(lower: &str) -> bool {
    GENERIC
        .iter()
        .any(|generic| lower == *generic || lower.ends_with(generic) || lower.contains("job failed: exit status"))
}

fn is_success_evidence(lower: &str) -> bool {
    [
        " passed",
        "healthy",
        "success",
        "exit_code=0",
        "exit code 0",
        "retaining the current",
    ]
    .iter()
    .any(|signal| lower.contains(signal))
        && !lower.contains("assertion failed")
        && !lower.contains("gate failed")
}

fn is_config_assignment(line: &str, lower: &str) -> bool {
    line.contains('=')
        && !lower.contains("error")
        && !lower.contains("failed")
        && !lower.contains("panic")
        && !lower.contains("cve-")
        && !lower.contains("package=")
        && !lower.contains("unexpected")
}

fn ci_timestamp_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?)\s+(?:[0-9]{2}[OEoe]\s+)?(.*)$",
        )
        .expect("valid CI timestamp regex")
    })
}

fn ci_code_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[0-9]{2}[OEoe]\s+(.*)$").expect("valid CI code regex"))
}

/// Strip GitLab runner / CI log prefixes so humans can read the message.
/// Examples removed: timestamps, `00O`/`01O`/`01E`, `section_start:` noise.
pub fn clean_ci_line(line: &str) -> String {
    let mut s = strip_ansi(line);
    s = s.trim().to_string();
    if let Some(caps) = ci_timestamp_re().captures(&s) {
        s = caps
            .get(2)
            .map(|m| m.as_str().to_string())
            .unwrap_or(s);
    } else if let Some(caps) = ci_code_re().captures(&s) {
        s = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or(s);
    }
    while s.starts_with('+') {
        s = s[1..].trim_start().to_string();
    }
    s
}

fn is_ci_noise_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("section_start:")
        || lower.starts_with("section_end:")
        || lower.starts_with("cleaning up project directory")
        || lower == "job failed: exit status 1"
        || lower.starts_with("error: job failed: exit status")
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(next) = chars.next() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub struct AnalyzeFailureTool;
#[async_trait]
impl Tool for AnalyzeFailureTool {
    fn name(&self) -> &str {
        "analyze_failure"
    }
    fn description(&self) -> &str {
        "Analyze logs or command output for the actionable root-cause candidate. Prefers the last hard failure over early warning-only lint noise, and suppresses generic wrappers such as exit status 1."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object","properties":{"text":{"type":"string"},"context_lines":{"type":"integer","minimum":1,"maximum":30}},"required":["text"]})
    }
    async fn execute(&self, arguments: Value) -> Result<ToolResult, ToolError> {
        let text = arguments["text"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("text required".into()))?;
        let context = arguments["context_lines"]
            .as_u64()
            .unwrap_or(8)
            .clamp(1, 30) as usize;
        Ok(ToolResult {
            output: serde_json::to_string_pretty(&analyze_failure_text(text, context))
                .map_err(|e| ToolError::Execution(e.to_string()))?,
            is_error: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefers_actionable_error_to_exit_wrapper() {
        let out = analyze_failure_text(
            "setup\nERROR: timed out waiting for pod/db\nERROR: Job failed: exit status 1",
            2,
        );
        assert_eq!(out["status"], "root_cause_candidate");
        assert!(out["first_meaningful_error"]
            .as_str()
            .unwrap()
            .contains("timed out"));
    }
    #[test]
    fn wrapper_only_is_inconclusive() {
        assert_eq!(
            analyze_failure_text("ERROR: Job failed: exit status 1", 2)["status"],
            "inconclusive"
        );
    }
    #[test]
    fn ignores_timeout_configuration_before_real_failure() {
        let out = analyze_failure_text("E2E_RESOURCE_TIMEOUT=600s\nssh: Permission denied (publickey).\nERROR: Job failed: exit status 1", 2);
        assert!(out["first_meaningful_error"]
            .as_str()
            .unwrap()
            .contains("Permission denied"));
    }
    #[test]
    fn ignores_success_assertions_before_real_failure() {
        let out = analyze_failure_text("topology assertions passed: status=Healthy\nssh: Permission denied (publickey).\nERROR: Job failed: exit status 1", 2);
        assert!(out["first_meaningful_error"]
            .as_str()
            .unwrap()
            .contains("Permission denied"));
    }

    #[test]
    fn cleans_gitlab_runner_prefixes() {
        let cleaned = clean_ci_line(
            "2026-12-27T05:18:17.087348Z 01E Trivy policy gate failed: remediate the reported fixable vulnerabilities.",
        );
        assert_eq!(
            cleaned,
            "Trivy policy gate failed: remediate the reported fixable vulnerabilities."
        );
    }

    #[test]
    fn prefers_trivy_gate_message_from_noisy_trace() {
        let trace = r#"
2026-12-27T05:18:17.062044Z 01O HIGH CVE-2026-97048 package=stdlib installed=v1.27.4 fixed=1.26.12, 1.27.5
2026-12-27T05:18:17.087275Z 01O Total fixable HIGH/CRITICAL findings: 12
2026-12-27T05:18:17.087348Z 01E Trivy policy gate failed: remediate the reported fixable vulnerabilities.
2026-12-27T05:18:17.551526Z 00O ERROR: Job failed: exit status 1
"#;
        let out = analyze_failure_text(trace, 3);
        assert_eq!(out["status"], "root_cause_candidate");
        let root = out["first_meaningful_error"].as_str().unwrap();
        assert!(
            root.contains("Trivy policy gate failed"),
            "unexpected root: {root}"
        );
        assert!(!root.contains("2026-12-27T"));
        assert!(!root.contains("01E"));
    }

    #[test]
    fn prefers_late_script_failure_over_warning_only_errcheck() {
        let trace = r#"
2026-12-27T01:42:23.003132Z 01O scripts/fortify_go_shadow_translate.go:105:21: Error return value of `mapFile.Close` is not checked (errcheck)
2026-12-27T01:42:23.003144Z 01O scripts/fortify_go_shadow_translate.go:106:14: Error return value of `fmt.Fprintln` is not checked (errcheck)
2026-12-27T01:42:23.019407Z 01O WARNING: golangci-lint reported issues, but this diagnostic run is warning-only because GO_LINT_ENFORCE=false.
2026-12-27T01:42:56.540253Z 01O $ bash hack/test-e2e-focused-snapshot-scope.sh
2026-12-27T01:42:56.615270Z 01E unexpected focused operator watch scope: cman-ns,oracle-database-operator-system,orestart-e2e
2026-12-27T01:42:57.320117Z 00O ERROR: Job failed: exit status 1
"#;
        let out = analyze_failure_text(trace, 4);
        assert_eq!(out["status"], "root_cause_candidate");
        let root = out["first_meaningful_error"].as_str().unwrap();
        assert!(
            root.contains("unexpected focused operator watch scope"),
            "unexpected root: {root}"
        );
        assert!(!root.to_ascii_lowercase().contains("errcheck"));
        assert_eq!(out["lint_warning_only"], true);
        let ctx = out["context"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            ctx.contains("test-e2e-focused-snapshot-scope.sh"),
            "context missing failing script: {ctx}"
        );
    }

    #[test]
    fn demotes_errcheck_even_without_explicit_warning_only_flag_when_hard_failure_exists() {
        let trace = r#"
scripts/fortify_go_shadow_translate.go:105:21: Error return value of `mapFile.Close` is not checked (errcheck)
$ bash hack/test-e2e-focused-snapshot-scope.sh
unexpected focused operator watch scope: cman-ns,oracle-database-operator-system,orestart-e2e
ERROR: Job failed: exit status 1
"#;
        let out = analyze_failure_text(trace, 3);
        let root = out["first_meaningful_error"].as_str().unwrap();
        assert!(
            root.contains("unexpected focused operator watch scope"),
            "unexpected root: {root}"
        );
    }

    #[test]
    fn real_pipeline_19467132_trace_prefers_watch_scope() {
        let path = "/tmp/harmony-acc/trace-65615326.txt";
        let Ok(trace) = std::fs::read_to_string(path) else {
            // Fixture is local/CI-optional; unit tests above cover the same logic.
            return;
        };
        let out = analyze_failure_text(&trace, 6);
        assert_eq!(out["status"], "root_cause_candidate");
        let root = out["first_meaningful_error"].as_str().unwrap();
        assert!(
            root.contains("unexpected focused operator watch scope"),
            "unexpected root from real trace: {root}"
        );
        assert!(!root.to_ascii_lowercase().contains("errcheck"));
    }
}
