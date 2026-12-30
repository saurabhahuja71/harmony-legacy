use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Planning,
    Active,
    Verifying,
    Complete,
    Blocked,
    NeedsUserInput,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    CodeChange,
    GitlabInvestigation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CriterionStatus {
    Pending,
    Satisfied,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskCriterion {
    pub id: String,
    pub description: String,
    pub status: CriterionStatus,
    pub blocker: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    pub criterion_id: String,
    pub source_tool: String,
    pub summary: String,
    pub recorded_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub success_criterion: String,
    pub status: CriterionStatus,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryAttempt {
    pub reason: String,
    pub strategy: String,
    pub recorded_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRunState {
    pub goal: String,
    #[serde(default = "default_task_kind")]
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub criteria: Vec<TaskCriterion>,
    pub evidence: Vec<Evidence>,
    pub blocker: Option<String>,
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    #[serde(default)]
    pub current_step: Option<usize>,
    #[serde(default)]
    pub recovery_attempts: Vec<RecoveryAttempt>,
    #[serde(default)]
    pub consecutive_no_progress_turns: u32,
}

fn default_task_kind() -> TaskKind {
    TaskKind::CodeChange
}

impl TaskRunState {
    pub fn is_gitlab_investigation(&self) -> bool {
        self.kind == TaskKind::GitlabInvestigation
    }

    pub fn code_change(goal: String) -> Self {
        Self {
            goal,
            kind: TaskKind::CodeChange,
            status: TaskStatus::Active,
            criteria: [
                ("inspect", "Inspect the relevant code before changing it"),
                ("edit", "Make the requested code change"),
                ("diff", "Inspect the resulting git diff"),
                ("verify", "Run a focused build or test that succeeds"),
            ]
            .into_iter()
            .map(|(id, description)| TaskCriterion {
                id: id.into(),
                description: description.into(),
                status: CriterionStatus::Pending,
                blocker: None,
            })
            .collect(),
            evidence: vec![],
            blocker: None,
            plan: Self::code_change_plan(),
            current_step: Some(0),
            recovery_attempts: vec![],
            consecutive_no_progress_turns: 0,
        }
    }
    fn code_change_plan() -> Vec<PlanStep> {
        [
            (
                "inspect",
                "Inspect relevant code",
                "Understand the target before editing",
            ),
            (
                "edit",
                "Apply the requested change",
                "Requested files are changed",
            ),
            ("diff", "Review the diff", "Diff matches the goal"),
            (
                "verify",
                "Run focused verification",
                "Test/build command exits successfully",
            ),
        ]
        .into_iter()
        .map(|(id, description, success_criterion)| PlanStep {
            id: id.into(),
            description: description.into(),
            success_criterion: success_criterion.into(),
            status: CriterionStatus::Pending,
        })
        .collect()
    }

    pub fn gitlab(goal: String) -> Self {
        Self {
            goal,
            kind: TaskKind::GitlabInvestigation,
            status: TaskStatus::Active,
            criteria: [
                (
                    "credential",
                    "Verify a GitLab credential without exposing it",
                ),
                ("pipelines", "Find failed scheduled pipelines"),
                ("jobs", "Identify failed jobs"),
                ("traces", "Collect bounded failure evidence"),
            ]
            .into_iter()
            .map(|(id, description)| TaskCriterion {
                id: id.into(),
                description: description.into(),
                status: CriterionStatus::Pending,
                blocker: None,
            })
            .collect(),
            evidence: vec![],
            blocker: None,
            plan: vec![],
            current_step: Some(0),
            recovery_attempts: vec![],
            consecutive_no_progress_turns: 0,
        }
    }
    pub fn pending(&self) -> Vec<&TaskCriterion> {
        self.criteria
            .iter()
            .filter(|c| c.status == CriterionStatus::Pending)
            .collect()
    }
    pub fn satisfy(&mut self, id: &str, source: &str, summary: String) {
        if let Some(c) = self.criteria.iter_mut().find(|c| c.id == id) {
            c.status = CriterionStatus::Satisfied;
            if let Some(step) = self.plan.iter_mut().find(|step| step.id == id) {
                step.status = CriterionStatus::Satisfied;
            }
            self.current_step = self
                .plan
                .iter()
                .position(|step| step.status == CriterionStatus::Pending);
            self.consecutive_no_progress_turns = 0;
            self.evidence.push(Evidence {
                criterion_id: id.into(),
                source_tool: source.into(),
                summary,
                recorded_at: Utc::now(),
            });
        }
    }
    pub fn block(&mut self, id: &str, reason: String) {
        if let Some(c) = self.criteria.iter_mut().find(|c| c.id == id) {
            c.status = CriterionStatus::Blocked;
            c.blocker = Some(reason.clone());
        }
        self.status = TaskStatus::Blocked;
        self.blocker = Some(reason);
    }
    pub fn record_recovery(&mut self, reason: impl Into<String>, strategy: impl Into<String>) {
        self.recovery_attempts.push(RecoveryAttempt {
            reason: reason.into(),
            strategy: strategy.into(),
            recorded_at: Utc::now(),
        });
    }
    pub fn complete(&mut self) {
        if self.pending().is_empty()
            && self
                .criteria
                .iter()
                .all(|c| c.status == CriterionStatus::Satisfied)
        {
            self.status = TaskStatus::Complete;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn code_change_task_requires_inspection_edit_diff_and_verification() {
        let mut task = TaskRunState::code_change("fix the test".into());
        assert!(!task.is_gitlab_investigation());
        for id in ["inspect", "edit", "diff"] {
            task.satisfy(id, "tool", "evidence".into());
        }
        task.complete();
        assert_eq!(task.status, TaskStatus::Active);
        task.satisfy("verify", "shell", "test passed".into());
        task.complete();
        assert_eq!(task.status, TaskStatus::Complete);
    }

    #[test]
    fn gitlab_task_is_marked_as_investigation() {
        let task = TaskRunState::gitlab("investigate pipeline".into());
        assert!(task.is_gitlab_investigation());
        assert!(task.criteria.iter().any(|c| c.id == "credential"));
    }

    #[test]
    fn gitlab_task_only_completes_after_all_criteria_have_evidence() {
        let mut task = TaskRunState::gitlab("check failures".into());
        task.satisfy("credential", "credential_status", "available".into());
        task.complete();
        assert_eq!(task.status, TaskStatus::Active);
        for id in ["pipelines", "jobs", "traces"] {
            task.satisfy(id, "gitlab_investigate_failed_jobs", "evidence".into());
        }
        task.complete();
        assert_eq!(task.status, TaskStatus::Complete);
    }
}
