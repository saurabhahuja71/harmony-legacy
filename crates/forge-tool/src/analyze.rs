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
    let lines: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("section_"))
        .collect();
    let actionable = lines.iter().position(|line| {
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
        ]
        .iter()
        .any(|signal| lower.contains(signal));
        let configuration_assignment = line.contains('=') && !explicit_failure;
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
            && !lower.contains("assertion failed");
        !configuration_assignment
            && !success_evidence
            && SIGNALS.iter().any(|signal| lower.contains(signal))
            && !GENERIC
                .iter()
                .any(|generic| lower == *generic || lower.ends_with(generic))
    });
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
            "context":lines.iter().rev().take(context_lines.max(1)).copied().collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>(),
            "missing_evidence":"No actionable failure preceded the generic wrapper. Inspect the complete log, artifact, stack trace, or failing command output.",
            "confidence":"low",
        }),
    }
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
}
