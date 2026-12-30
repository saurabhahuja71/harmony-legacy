use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Active,
    Complete,
    Blocked,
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
pub struct TaskRunState {
    pub goal: String,
    pub status: TaskStatus,
    pub criteria: Vec<TaskCriterion>,
    pub evidence: Vec<Evidence>,
    pub blocker: Option<String>,
}

impl TaskRunState {
    pub fn code_change(goal: String) -> Self {
        Self {
            goal,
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
        }
    }

    pub fn gitlab(goal: String) -> Self {
        Self {
            goal,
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
