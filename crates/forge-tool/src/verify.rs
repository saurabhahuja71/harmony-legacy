use crate::{Tool, ToolError, ToolResult};
use async_trait::async_trait;
use forge_safety::{AuditLogger, Sandbox};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct RunTestsTool {
    sandbox: Arc<Sandbox>,
    audit: Arc<AuditLogger>,
    max_timeout: u64,
}
impl RunTestsTool {
    pub fn new(sandbox: Arc<Sandbox>, audit: Arc<AuditLogger>, max_timeout: u64) -> Self {
        Self {
            sandbox,
            audit,
            max_timeout,
        }
    }
}
#[async_trait]
impl Tool for RunTestsTool {
    fn name(&self) -> &str {
        "run_tests"
    }
    fn description(&self) -> &str {
        "Run a focused test, build, type-check, or lint command. Returns structured exit status and bounded output; use this as verification evidence."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object","properties":{"command":{"type":"string"},"working_dir":{"type":"string"},"purpose":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1}},"required":["command","purpose"]})
    }
    async fn execute(&self, arguments: Value) -> Result<ToolResult, ToolError> {
        let command = arguments["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("command required".into()))?;
        self.sandbox.validate_command(command)?;
        let cwd = match arguments["working_dir"].as_str() {
            Some(path) => self.sandbox.resolve_path(path)?,
            None => self.sandbox.workspace().to_path_buf(),
        };
        let timeout = arguments["timeout_secs"]
            .as_u64()
            .unwrap_or(self.max_timeout)
            .min(self.max_timeout);
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(timeout),
            tokio::process::Command::new("bash")
                .arg("-c")
                .arg(command)
                .current_dir(&cwd)
                .output(),
        )
        .await;
        let (exit_code, stdout, stderr, timed_out) = match result {
            Ok(Ok(out)) => (
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout).to_string(),
                String::from_utf8_lossy(&out.stderr).to_string(),
                false,
            ),
            Ok(Err(e)) => return Err(ToolError::Execution(e.to_string())),
            Err(_) => (
                -1,
                String::new(),
                format!("timed out after {timeout}s"),
                true,
            ),
        };
        let text = format!("{stdout}\n{stderr}");
        let tail = text
            .chars()
            .rev()
            .take(4000)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        let output=json!({"command":command,"purpose":arguments["purpose"],"exit_code":exit_code,"timed_out":timed_out,"elapsed_ms":started.elapsed().as_millis(),"output_tail":tail}).to_string();
        self.audit.log(
            "run_tests",
            "verify",
            json!({"command":command,"exit_code":exit_code,"timed_out":timed_out}),
            exit_code == 0 && !timed_out,
        );
        Ok(ToolResult {
            output,
            is_error: exit_code != 0 || timed_out,
        })
    }
}
