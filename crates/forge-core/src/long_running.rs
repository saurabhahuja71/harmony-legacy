//! Durable long-running / polling goals persisted with the session.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// Default poll interval when the user asks to keep checking (3 minutes).
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 180;
/// Floor / ceiling for poll intervals.
pub const MIN_POLL_INTERVAL_SECS: u64 = 30;
pub const MAX_POLL_INTERVAL_SECS: u64 = 3600;
/// Default max duration when poll language is present but no duration given (1 hour).
pub const DEFAULT_MAX_DURATION_SECS: i64 = 3600;
/// Cap on max duration (24 hours) so a mis-parse cannot run forever.
pub const MAX_DURATION_SECS: i64 = 24 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LongRunningLastStatus {
    Unknown,
    Failed,
    Green,
    Blocked,
}

impl LongRunningLastStatus {
    pub fn as_label(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::Green => "green",
            Self::Blocked => "blocked",
        }
    }
}

/// A user-requested continuous poll/fix/rerun goal that survives turns and resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LongRunningGoal {
    pub goal: String,
    pub success_criteria: String,
    pub poll_interval_secs: u64,
    pub started_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    #[serde(default)]
    pub last_check_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_status: Option<LongRunningLastStatus>,
    #[serde(default)]
    pub target_url: Option<String>,
    /// True while waiting for the user (ask_options / approval / explicit pause).
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub cycle: u32,
    /// User cancelled via /stop or "stop polling".
    #[serde(default)]
    pub cancelled: bool,
}

impl LongRunningGoal {
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        !self.cancelled && !self.paused && now < self.ends_at
    }

    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        now >= self.ends_at
    }

    pub fn status_line(&self, now: DateTime<Utc>) -> String {
        if self.cancelled {
            return "Long-running goal cancelled".into();
        }
        if self.is_expired(now) {
            return format!(
                "Long-running goal ended · last: {}",
                self.last_status
                    .as_ref()
                    .map(|s| s.as_label())
                    .unwrap_or("unknown")
            );
        }
        let mins = (self.poll_interval_secs / 60).max(1);
        let until = self.ends_at.format("%H:%M");
        let last = self
            .last_status
            .as_ref()
            .map(|s| s.as_label())
            .unwrap_or("pending");
        let pause = if self.paused { " · paused" } else { "" };
        format!("Polling every {mins}m · until {until} · last: {last}{pause} · cycle {}", self.cycle)
    }

    pub fn next_poll_prompt(&self) -> String {
        let url = self
            .target_url
            .as_deref()
            .unwrap_or("(use the URL or target from the goal / prior context)");
        format!(
            "[long-running poll cycle {}] Re-check status for: {}\n\
             Target: {url}\n\
             Success when: {}\n\
             If still failing: investigate root cause, propose/apply a fix or retry with confirmation, then continue.\n\
             If green: confirm success briefly. Do not stop the long-running goal unless success is verified or you must ask_options because you are blocked.\n\
             Ends at {} UTC. Say nothing about stopping unless the user cancelled.",
            self.cycle.saturating_add(1),
            self.goal,
            self.success_criteria,
            self.ends_at.format("%Y-%m-%d %H:%M")
        )
    }
}

/// True when the user is asking for continuous / polling / long-duration work.
pub fn is_long_running_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    let poll = lower.contains("poll")
        || lower.contains("keep ")
        || lower.contains("continuously")
        || lower.contains("continuous")
        || lower.contains("in a loop")
        || lower.contains("keep fixing")
        || lower.contains("keep going")
        || lower.contains("keep retry")
        || lower.contains("rerunning")
        || lower.contains("re-running")
        || lower.contains("watch ")
        || lower.contains("monitor ");
    let duration = lower.contains("hour")
        || lower.contains(" hours")
        || lower.contains("minute")
        || matches_duration_token(&lower);
    poll || (duration && (lower.contains("next ") || lower.contains("for the next")))
}

pub fn is_stop_long_running_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("stop polling")
        || lower.contains("cancel polling")
        || lower.contains("stop the loop")
        || lower.contains("cancel the loop")
        || lower.contains("stop long-running")
        || lower.contains("stop long running")
        || lower.trim() == "stop goal"
        || lower.trim() == "/stop"
}

/// Parse a durable goal from a user request. Returns None if not long-running language.
pub fn parse_long_running_goal(text: &str, now: DateTime<Utc>) -> Option<LongRunningGoal> {
    if !is_long_running_request(text) {
        return None;
    }
    let poll_interval_secs = parse_poll_interval_secs(text).unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    let duration_secs = parse_max_duration_secs(text).unwrap_or(DEFAULT_MAX_DURATION_SECS);
    let duration_secs = duration_secs.clamp(60, MAX_DURATION_SECS);
    let poll_interval_secs =
        poll_interval_secs.clamp(MIN_POLL_INTERVAL_SECS, MAX_POLL_INTERVAL_SECS);
    let target_url = text
        .split_whitespace()
        .find(|w| w.starts_with("https://") && w.contains("/-/"))
        .map(|w| w.trim_matches(|c: char| ",.;)".contains(c)).to_string());
    Some(LongRunningGoal {
        goal: text.chars().take(500).collect(),
        success_criteria: "Target CI/tests/MR is green (or user-confirmed success)".into(),
        poll_interval_secs,
        started_at: now,
        ends_at: now + Duration::seconds(duration_secs),
        last_check_at: None,
        last_status: Some(LongRunningLastStatus::Unknown),
        target_url,
        paused: false,
        cycle: 0,
        cancelled: false,
    })
}

fn matches_duration_token(lower: &str) -> bool {
    // e.g. 12h, 12hr, 90m
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'h' || bytes[i] == b'm') {
                let _ = start;
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn parse_poll_interval_secs(text: &str) -> Option<u64> {
    let lower = text.to_lowercase();
    // "every 5 minutes" / "every 2m" / "poll every 180 seconds"
    if let Some(rest) = lower.split("every ").nth(1) {
        return parse_duration_to_secs(rest.trim());
    }
    if let Some(idx) = lower.find("interval ") {
        return parse_duration_to_secs(lower[idx + "interval ".len()..].trim());
    }
    None
}

fn parse_max_duration_secs(text: &str) -> Option<i64> {
    let lower = text.to_lowercase();
    for marker in ["for the next ", "for next ", "next ", "for "] {
        if let Some(rest) = lower.split(marker).nth(1) {
            if let Some(secs) = parse_duration_to_secs(rest.trim()) {
                return Some(secs as i64);
            }
        }
    }
    parse_duration_to_secs(&lower).map(|s| s as i64)
}

fn parse_duration_to_secs(s: &str) -> Option<u64> {
    // Parse only the first "<number><unit>" so
    // "every 5 minutes for the next 2 hours" → 5 minutes (not 5 hours).
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let n: u64 = s[start..i].parse().ok()?;
    let after = s[i..].trim_start().to_lowercase();
    // Compact unit glued to the number: 12h / 5m / 30s
    if after.starts_with('h') {
        return Some(n.saturating_mul(3600));
    }
    if after.starts_with('m') {
        return Some(n.saturating_mul(60));
    }
    if after.starts_with('s') {
        return Some(n);
    }
    // Spaced unit word: "5 minutes", "2 hours"
    let unit = after.split_whitespace().next().unwrap_or("");
    if unit.starts_with("hour") || unit.starts_with("hr") {
        return Some(n.saturating_mul(3600));
    }
    if unit.starts_with("minute") || unit.starts_with("min") {
        return Some(n.saturating_mul(60));
    }
    if unit.starts_with("second") {
        return Some(n);
    }
    // Bare number after "every" → minutes
    if unit.is_empty() {
        return Some(n.saturating_mul(60));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_twelve_hour_poll_and_fix_request() {
        let msg = "poll and keep fixing/rerunning this pipeline for the next 12 hours https://example.com/g/p/-/pipelines/1";
        assert!(is_long_running_request(msg));
        let now = Utc::now();
        let goal = parse_long_running_goal(msg, now).expect("goal");
        assert_eq!(goal.poll_interval_secs, DEFAULT_POLL_INTERVAL_SECS);
        let dur = (goal.ends_at - goal.started_at).num_seconds();
        assert!((11 * 3600..13 * 3600).contains(&dur), "dur={dur}");
        assert!(goal.target_url.as_ref().unwrap().contains("/-/pipelines/1"));
        assert!(goal.is_active(now));
    }

    #[test]
    fn parses_custom_interval() {
        let msg = "keep polling every 5 minutes for the next 2 hours";
        let goal = parse_long_running_goal(msg, Utc::now()).unwrap();
        assert_eq!(goal.poll_interval_secs, 300);
        let dur = (goal.ends_at - goal.started_at).num_seconds();
        assert!((2 * 3600 - 60..2 * 3600 + 60).contains(&dur));
    }

    #[test]
    fn stop_phrases_detected() {
        assert!(is_stop_long_running_request("stop polling please"));
        assert!(is_stop_long_running_request("/stop"));
        assert!(!is_stop_long_running_request("stop the build failure"));
    }

    #[test]
    fn ordinary_fix_request_is_not_long_running() {
        assert!(!is_long_running_request(
            "fix the compile error in src/lib.rs"
        ));
        assert!(parse_long_running_goal("fix the compile error", Utc::now()).is_none());
    }
}
