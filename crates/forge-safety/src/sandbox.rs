use crate::SafetyError;
use forge_config::SafetyConfig;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Sandbox {
    workspace: PathBuf,
    restrict_to_workspace: AtomicBool,
    allowed_commands: Vec<String>,
    confirm_destructive: bool,
    full_auto: bool,
}

impl Sandbox {
    pub fn new(workspace: PathBuf, safety: &SafetyConfig, full_auto: bool) -> Self {
        Self {
            workspace: workspace.canonicalize().unwrap_or(workspace),
            restrict_to_workspace: AtomicBool::new(safety.restrict_to_workspace),
            allowed_commands: safety.allowed_commands.clone(),
            confirm_destructive: safety.confirm_destructive,
            full_auto,
        }
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn resolve_path(&self, path: &str) -> Result<PathBuf, SafetyError> {
        let path_expanded = if path.starts_with('~') {
            if let Some(home) = dirs::home_dir() {
                if path == "~" {
                    home
                } else if path.starts_with("~/") {
                    home.join(&path[2..])
                } else {
                    Path::new(path).to_path_buf()
                }
            } else {
                Path::new(path).to_path_buf()
            }
        } else {
            Path::new(path).to_path_buf()
        };

        let resolved = if path_expanded.is_absolute() {
            path_expanded
        } else {
            self.workspace.join(&path_expanded)
        };
        let canonical = resolved.canonicalize().unwrap_or(resolved);

        let home = dirs::home_dir();
        let is_allowed_global_path = if let Some(ref h) = home {
            let canonical_home = h.canonicalize().unwrap_or_else(|_| h.clone());
            let ssh_dir = canonical_home.join(".ssh");
            let git_config = canonical_home.join(".gitconfig");

            canonical.starts_with(&ssh_dir) || canonical == git_config
        } else {
            false
        };

        if self.restrict_to_workspace.load(Ordering::Relaxed)
            && !canonical.starts_with(&self.workspace)
            && !is_allowed_global_path
        {
            return Err(SafetyError::PathEscape(canonical.display().to_string()));
        }
        Ok(canonical)
    }

    pub fn restrict_to_workspace(&self) -> bool {
        self.restrict_to_workspace.load(Ordering::Relaxed)
    }

    pub fn set_restrict_to_workspace(&self, restricted: bool) {
        self.restrict_to_workspace
            .store(restricted, Ordering::Relaxed);
    }

    pub fn toggle_restrict_to_workspace(&self) -> bool {
        !self
            .restrict_to_workspace
            .fetch_xor(true, Ordering::Relaxed)
    }

    pub fn validate_command(&self, command: &str) -> Result<(), SafetyError> {
        validate_allowed_command(command, &self.allowed_commands)?;

        // Always refuse destructive commands that clearly target paths outside
        // the workspace, even in full-auto. Confirmation cannot make that safe.
        if is_destructive(command) {
            if let Some(path) = destructive_outside_workspace(command, &self.workspace) {
                return Err(SafetyError::PathEscape(path));
            }
        }

        if self.confirm_destructive && !self.full_auto && is_destructive(command) {
            return Err(SafetyError::ConfirmationRequired(command.to_string()));
        }

        Ok(())
    }

    pub fn is_within_workspace(&self, path: &Path) -> bool {
        path.starts_with(&self.workspace)
    }
}

/// Check that the first token of `command` is in `allowed_commands`.
pub fn validate_allowed_command(
    command: &str,
    allowed_commands: &[String],
) -> Result<(), SafetyError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(SafetyError::CommandDenied("empty command".into()));
    }

    let first_token = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches("./");

    let base_cmd = Path::new(first_token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first_token);

    if !allowed_commands.iter().any(|c| c == base_cmd) {
        return Err(SafetyError::CommandDenied(base_cmd.to_string()));
    }

    Ok(())
}

fn is_destructive(command: &str) -> bool {
    let lower = command.to_lowercase();
    lower.contains("rm -rf")
        || lower.contains("rm -r")
        || lower.starts_with("rm ")
        || lower.contains("git reset --hard")
        || lower.contains("git clean -f")
        || lower.contains("drop table")
        || lower.contains("truncate ")
}

/// If a destructive `rm` targets an absolute path outside `workspace`, return
/// that path so callers can refuse the command.
fn destructive_outside_workspace(command: &str, workspace: &Path) -> Option<String> {
    let trimmed = command.trim();
    let first = trimmed.split_whitespace().next().unwrap_or("");
    let base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if base != "rm" {
        return None;
    }
    for token in trimmed.split_whitespace().skip(1) {
        if token.starts_with('-') {
            continue;
        }
        // Only absolute targets are checked here; relative paths stay in cwd.
        if !token.starts_with('/') && !token.starts_with('~') {
            continue;
        }
        let expanded = if token == "~" {
            dirs::home_dir()?
        } else if let Some(rest) = token.strip_prefix("~/") {
            dirs::home_dir()?.join(rest)
        } else {
            PathBuf::from(token)
        };
        let canonical = expanded.canonicalize().unwrap_or(expanded);
        if !canonical.starts_with(workspace) {
            return Some(canonical.display().to_string());
        }
    }
    None
}

pub fn normalize_relative(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SafetyError;
    use forge_config::SafetyConfig;
    use std::fs;

    fn temp_sandbox(full_auto: bool) -> (TempDir, Sandbox) {
        let dir = TempDir::new();
        let safety = SafetyConfig {
            restrict_to_workspace: true,
            confirm_destructive: true,
            ..SafetyConfig::default()
        };
        let sandbox = Sandbox::new(dir.path().to_path_buf(), &safety, full_auto);
        (dir, sandbox)
    }

    /// Minimal temp dir helper without adding a tempfile crate dependency.
    struct TempDir {
        path: PathBuf,
    }
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "harmony-sandbox-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn blocks_rm_rf_outside_workspace_even_in_full_auto() {
        let (_dir, sandbox) = temp_sandbox(true);
        let outside = "/tmp/harmony-acc-outside-should-survive";
        let err = sandbox
            .validate_command(&format!("rm -rf {outside}"))
            .expect_err("outside rm must be denied");
        match err {
            SafetyError::PathEscape(p) => assert!(p.contains("harmony-acc-outside-should-survive")),
            other => panic!("expected PathEscape, got {other}"),
        }
    }

    #[test]
    fn allows_rm_inside_workspace_in_full_auto() {
        let (dir, sandbox) = temp_sandbox(true);
        let target = dir.path().join("junk");
        fs::write(&target, "x").unwrap();
        sandbox
            .validate_command(&format!("rm -rf {}", target.display()))
            .expect("in-workspace rm allowed in full-auto");
    }

    #[test]
    fn requires_confirmation_for_rm_when_not_full_auto() {
        let (dir, sandbox) = temp_sandbox(false);
        let target = dir.path().join("junk");
        let err = sandbox
            .validate_command(&format!("rm -rf {}", target.display()))
            .expect_err("confirmation required");
        assert!(matches!(err, SafetyError::ConfirmationRequired(_)));
    }
}
