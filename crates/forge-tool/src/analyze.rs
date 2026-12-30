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
const SIGNALS: &[&str] = &[
    "error:",
    "error ",
    "failed:",
    "panic",
    "assertion",
    "timed out",
    "timeout",
    "not found",
    "permission denied",
    "connection refused",
    "cannot ",
];

pub fn analyze_failure_text(text: &str, context_lines: usize) -> Value {
    let clean = strip_ansi(text);
    let lines: Vec<String> = clean
        .lines()
        .map(clean_ci_line)
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty() && !is_ci_noise_line(line))
        .collect();
    let is_actionable = |line: &str| -> bool {
        let lower = line.to_ascii_lowercase();
        let explicit_failure = [
            "error",
            "failed",
            "panic",
            "assert",
            "permission denied",
            "connection refused",
            "not found",
            "cannot ",
            "cve-",
            "vulnerability",
            "trivy",
        ]
        .iter()
        .any(|signal| lower.contains(signal));
        let configuration_assignment = line.contains('=')
            && !explicit_failure
            && !lower.contains("cve-")
            && !lower.contains("package=");
        let success_evidence = [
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
            && !lower.contains("gate failed");
        !configuration_assignment
            && !success_evidence
            && SIGNALS
                .iter()
                .copied()
                .chain(["cve-", "vulnerability", "trivy"].into_iter())
                .any(|signal| lower.contains(signal))
            && !GENERIC
                .iter()
                .any(|generic| lower == *generic || lower.ends_with(generic))
    };
    // Prefer a summary/gate/error line over individual CVE inventory rows.
    let preferred = lines.iter().position(|line| {
        let lower = line.to_ascii_lowercase();
        is_actionable(line)
            && (lower.contains("gate failed")
                || lower.contains("policy")
                || lower.contains("error:")
                || (lower.contains("failed") && !lower.contains("cve-")))
    });
    let actionable = preferred.or_else(|| lines.iter().position(|line| is_actionable(line)));
    match actionable {
        Some(index) => {
            let start = index.saturating_sub(context_lines);
            let end = (index + context_lines + 1).min(lines.len());
            json!({
                "status":"root_cause_candidate",
                "first_meaningful_error":lines[index],
                "context":lines[start..end],
                "confidence":"medium",
                "generic_wrapper_suppressed": lines.iter().any(|line| GENERIC.iter().any(|generic| line.to_ascii_lowercase().contains(generic))),
            })
        }
        None => json!({
            "status":"inconclusive",
            "first_meaningful_error":Value::Null,
            "context":lines.iter().rev().take(context_lines.max(1)).cloned().collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>(),
            "missing_evidence":"No actionable failure preceded the generic wrapper. Inspect the complete log, artifact, stack trace, or failing command output.",
            "confidence":"low",
        }),
    }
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
        "Analyze logs or command output for the first actionable root-cause candidate. It suppresses generic wrapper errors such as exit status 1 and returns inconclusive when evidence is insufficient."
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
}
