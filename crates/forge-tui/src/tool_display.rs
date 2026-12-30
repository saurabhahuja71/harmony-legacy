//! Quiet defaults for tool cards in the transcript.

/// Collapse tool detail when the body has more than this many lines.
pub const TOOL_CARD_COLLAPSE_THRESHOLD: usize = 3;

/// One-line summary shown in the tool-card header.
pub fn summarize_tool_output(name: &str, output: &str, is_error: bool) -> String {
    let trimmed = output.trim();
    if is_error {
        return humanize_tool_error(name, trimmed);
    }
    if trimmed.is_empty() {
        return "ok".into();
    }
    match name {
        "grep" | "search" | "search_files" => summarize_grep(trimmed),
        "list_dir" | "list_directory" => summarize_list_dir(trimmed),
        "shell" | "run_terminal_command" => summarize_shell(trimmed),
        "read_file" | "read" => summarize_read(trimmed),
        "git_status" | "git_diff" | "git_log" => summarize_lines(name, trimmed),
        "gitlab_investigate_failed_jobs" => summarize_gitlab(trimmed),
        _ => summarize_generic(trimmed),
    }
}

/// Indented detail body for expand/collapse. Empty when there is nothing useful.
pub fn format_tool_detail(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let truncated = truncate_chars(trimmed, 3500);
    let mut body = String::new();
    for line in truncated.lines() {
        body.push_str("  ");
        body.push_str(line);
        body.push('\n');
    }
    body
}

/// Short human-readable failure reason for the header.
pub fn humanize_tool_error(name: &str, output: &str) -> String {
    let lower = output.to_ascii_lowercase();
    if lower.contains("path escapes workspace") {
        return "blocked: path outside workspace — use a workspace-relative path".into();
    }
    if lower.contains("command not allowed") {
        return "blocked: command not on allow-list — use read_file/search/git or ask for approval"
            .into();
    }
    if lower.contains("not approved") || lower.contains("proposal not approved") {
        return "skipped: not approved".into();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "timed out".into();
    }
    if lower.starts_with("exit_code:") {
        if let Some(code) = trimmed_exit_code(output) {
            return format!("exit {code}");
        }
    }
    let first = output.lines().next().unwrap_or(output).trim();
    let cleaned = first
        .strip_prefix("safety:")
        .or_else(|| first.strip_prefix("Safety:"))
        .unwrap_or(first)
        .trim();
    let short = truncate_chars(cleaned, 140);
    if short.is_empty() {
        format!("{name} failed")
    } else {
        short
    }
}

pub fn humanize_provider_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("resource-exhausted")
        || lower.contains("tokens per minute")
        || lower.contains("rate limit")
    {
        return "rate limited (TPM/quota)".into();
    }
    if lower.contains("401") || lower.contains("unauthorized") {
        return "unauthorized — check API credentials".into();
    }
    if lower.contains("403") || lower.contains("forbidden") {
        return "forbidden — check provider permissions".into();
    }
    if lower.contains("500") || lower.contains("502") || lower.contains("503") {
        return "provider temporarily unavailable".into();
    }
    // Prefer status line without dumping JSON bodies.
    if let Some(idx) = raw.find('{') {
        let head = raw[..idx].trim().trim_end_matches(':').trim();
        if !head.is_empty() {
            return truncate_chars(head, 120);
        }
    }
    truncate_chars(raw.lines().next().unwrap_or(raw).trim(), 120)
}

fn summarize_grep(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return "0 matches".into();
    }
    let mut files = std::collections::BTreeSet::new();
    let mut matches = 0usize;
    for line in &lines {
        matches += 1;
        if let Some((path, _)) = line.split_once(':') {
            if path.contains('/') || path.ends_with(".rs") || path.ends_with(".go") {
                files.insert(path);
            }
        }
    }
    if files.is_empty() {
        format!("{matches} matches")
    } else {
        format!(
            "{matches} match{} in {} file{}",
            if matches == 1 { "" } else { "es" },
            files.len(),
            if files.len() == 1 { "" } else { "s" }
        )
    }
}

fn summarize_list_dir(output: &str) -> String {
    let n = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .count();
    format!("{n} entr{}", if n == 1 { "y" } else { "ies" })
}

fn summarize_shell(output: &str) -> String {
    if let Some(code) = trimmed_exit_code(output) {
        if code == 0 {
            let stdout_lines = extract_section(output, "--- stdout ---")
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .count();
            if stdout_lines == 0 {
                return "exit 0".into();
            }
            return format!("exit 0 · {stdout_lines} line{}", if stdout_lines == 1 { "" } else { "s" });
        }
        return format!("exit {code}");
    }
    summarize_generic(output)
}

fn summarize_read(output: &str) -> String {
    let n = output.lines().count();
    format!("{n} line{}", if n == 1 { "" } else { "s" })
}

fn summarize_lines(name: &str, output: &str) -> String {
    let n = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .count();
    format!("{name}: {n} line{}", if n == 1 { "" } else { "s" })
}

fn summarize_gitlab(output: &str) -> String {
    if output.to_ascii_lowercase().contains("root cause") {
        return "investigation report ready".into();
    }
    summarize_generic(output)
}

fn summarize_generic(output: &str) -> String {
    let n = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .count();
    if n <= 1 {
        truncate_chars(output.lines().next().unwrap_or(output).trim(), 100)
    } else {
        format!("{n} lines")
    }
}

fn trimmed_exit_code(output: &str) -> Option<i32> {
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("exit_code:") {
            return rest.trim().parse().ok();
        }
        if let Some(rest) = line.strip_prefix("exit code:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

fn extract_section<'a>(output: &'a str, marker: &str) -> &'a str {
    let Some(start) = output.find(marker) else {
        return "";
    };
    let after = &output[start + marker.len()..];
    if let Some(end) = after.find("--- stderr ---") {
        after[..end].trim()
    } else {
        after.trim()
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grep_summary_counts_files_and_matches() {
        let out = "a.rs:1:foo\na.rs:2:bar\nb.rs:3:baz\n";
        assert_eq!(summarize_tool_output("grep", out, false), "3 matches in 2 files");
    }

    #[test]
    fn list_dir_summary() {
        assert_eq!(
            summarize_tool_output("list_dir", "Cargo.toml\nsrc\nREADME.md\n", false),
            "3 entries"
        );
    }

    #[test]
    fn shell_success_and_failure_summaries() {
        let ok = "exit_code: 0\n--- stdout ---\nhi\n\n--- stderr ---\n";
        assert_eq!(summarize_tool_output("shell", ok, false), "exit 0 · 1 line");
        let bad = "exit_code: 2\n--- stdout ---\n\n--- stderr ---\nboom\n";
        assert_eq!(summarize_tool_output("shell", bad, true), "exit 2");
    }

    #[test]
    fn safety_errors_are_short_and_actionable() {
        let msg = "safety: path escapes workspace: /etc/passwd";
        let s = summarize_tool_output("shell", msg, true);
        assert!(s.contains("blocked"));
        assert!(s.contains("workspace"));
        assert!(!s.contains("/etc/passwd"));
    }

    #[test]
    fn empty_detail_for_blank_output() {
        assert!(format_tool_detail("   ").is_empty());
    }

    #[test]
    fn provider_error_strips_json_body() {
        let raw = r#"429 Too Many Requests: {"error":{"message":"Too many tokens","code":"rate_limit"}}"#;
        let h = humanize_provider_error(raw);
        assert!(h.contains("rate limited"));
        assert!(!h.contains("{"));
    }
}
