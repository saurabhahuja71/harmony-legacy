pub mod audit;
pub mod sandbox;
pub mod trust;

pub use audit::AuditLogger;
pub use sandbox::{validate_allowed_command, Sandbox};
pub use trust::WorkspaceTrust;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SafetyError {
    #[error(
        "blocked: path escapes workspace ({0}). Use a path under the current workspace."
    )]
    PathEscape(String),
    #[error("workspace not trusted: {0}")]
    UntrustedWorkspace(String),
    #[error(
        "blocked: command not allowed ({0}). Prefer read_file/search/git tools, or ask for approval."
    )]
    CommandDenied(String),
    #[error("destructive action requires confirmation: {0}")]
    ConfirmationRequired(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub tool: String,
    pub action: String,
    pub details: serde_json::Value,
    pub success: bool,
}
