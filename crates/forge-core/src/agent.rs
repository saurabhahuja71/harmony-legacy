use crate::events::AgentEvent;
use crate::hooks::{HookContext, HookPhase, HookRegistry};
use crate::session::Session;
use crate::summarize::{estimate_tokens, summarize_messages};
use crate::task::{TaskRunState, TaskStatus};
use anyhow::Result;
use chrono::Utc;
use forge_config::ForgeConfig;
use forge_provider::{
    ChatRequest, FunctionCall, LlmProvider, Message, ProviderError, ProviderRouter, StreamEvent,
    ToolCall,
};
use forge_tool::ToolRegistry;
use futures::StreamExt;
use parking_lot::RwLock;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const MAX_RETRIES: u32 = 6;

/// Transient provider failures worth retrying: network errors, 429 rate
/// limits, 5xx server errors, and common "try again" messages.
fn is_retriable(err: &ProviderError) -> bool {
    match err {
        ProviderError::Http(_) => true,
        ProviderError::Api(msg) => {
            let lower = msg.to_lowercase();
            ["429", "500", "502", "503", "504", "529"]
                .iter()
                .any(|code| lower.contains(code))
                || lower.contains("timeout")
                || lower.contains("temporarily")
                || lower.contains("overloaded")
                || lower.contains("too many requests")
                || lower.contains("resource-exhausted")
                || lower.contains("throttled")
                || lower.contains("rate limit")
                || lower.contains("unavailable")
        }
        _ => false,
    }
}

fn is_rate_limited(err: &ProviderError) -> bool {
    match err {
        ProviderError::Api(msg) => {
            let lower = msg.to_lowercase();
            lower.contains("429")
                || lower.contains("too many requests")
                || lower.contains("resource-exhausted")
                || lower.contains("throttled")
                || lower.contains("rate limit")
                || lower.contains("tokens per minute")
        }
        _ => false,
    }
}

/// Backoff for transient failures. Rate limits use a longer floor so TPM
/// windows can recover instead of burning the remaining retry budget.
fn backoff(attempt: u32, rate_limited: bool) -> Duration {
    if rate_limited {
        let secs = 15u64.saturating_mul(1u64 << attempt.min(3)).min(120);
        Duration::from_secs(secs)
    } else {
        Duration::from_millis(500 * (1u64 << attempt.min(4)))
    }
}

fn retry_after_hint(err: &ProviderError) -> Option<u64> {
    let msg = match err {
        ProviderError::Api(msg) | ProviderError::Http(msg) => msg.as_str(),
        _ => return None,
    };
    // Prefer an explicit hint embedded by the provider layer.
    for part in msg.split(|c: char| c.is_whitespace() || c == ';' || c == ',') {
        if let Some(v) = part
            .strip_prefix("retry_after=")
            .or_else(|| part.strip_prefix("retry-after="))
        {
            if let Ok(secs) = v.trim_matches(|c: char| !c.is_ascii_digit()).parse::<u64>() {
                return Some(secs.min(300));
            }
        }
    }
    None
}

fn humanize_provider_failure(err: &ProviderError, rate_limited: bool, attempts: u32) -> String {
    if rate_limited {
        format!(
            "Rate limited after {attempts} attempts. Wait a minute for TPM to recover, raise the provider limit, or switch providers (for example `oh-sol` / OCI Sol)."
        )
    } else {
        let brief_owned = match err {
            ProviderError::Api(msg) | ProviderError::Http(msg) => {
                msg.lines().next().unwrap_or(msg).trim().to_string()
            }
            other => other.to_string(),
        };
        let brief = if brief_owned.len() > 160 {
            format!("{}…", &brief_owned[..160])
        } else {
            brief_owned
        };
        format!("Provider error after {attempts} attempts: {brief}")
    }
}

fn is_sandbox_block_message(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("path escapes workspace")
        || lower.contains("command not allowed")
        || lower.contains("blocked: path escapes")
        || lower.contains("blocked: command not allowed")
}

/// Interactive checkpoint for approving destructive tool calls. When no
/// receiver is wired up (headless mode), every request is allowed through;
/// the sandbox allow-list and destructive-command checks still apply.
#[derive(Clone, Debug, Default)]
pub struct ApprovalGate {
    inner: Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<bool>>>>,
}

impl ApprovalGate {
    /// Build a live gate backed by the given response channel.
    pub fn new(rx: mpsc::UnboundedReceiver<bool>) -> Self {
        Self {
            inner: Some(Arc::new(tokio::sync::Mutex::new(rx))),
        }
    }

    /// Headless gate: never blocks, always approves.
    pub fn none() -> Self {
        Self { inner: None }
    }

    /// Whether this gate is interactive (has a live response channel).
    pub fn is_interactive(&self) -> bool {
        self.inner.is_some()
    }

    /// Emit an `ApprovalRequest` event, then block until the operator answers.
    /// Returns `true` when the call may proceed.
    pub async fn ask(&self, tool_name: &str, arguments: &str, emit: &impl Fn(AgentEvent)) -> bool {
        let Some(rx) = &self.inner else {
            return true;
        };
        emit(AgentEvent::ApprovalRequest {
            tool_name: tool_name.to_string(),
            arguments: arguments.to_string(),
        });
        rx.lock().await.recv().await.unwrap_or(false)
    }
}

/// Channel-backed interactive multiple-choice prompt. When no receiver is
/// wired up (headless mode), `ask` returns `None` so callers can degrade
/// gracefully instead of blocking forever.
#[derive(Clone, Debug, Default)]
pub struct OptionsGate {
    inner: Option<Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>>,
}

impl OptionsGate {
    /// Build a live gate backed by the given response channel.
    pub fn new(rx: mpsc::UnboundedReceiver<String>) -> Self {
        Self {
            inner: Some(Arc::new(tokio::sync::Mutex::new(rx))),
        }
    }

    /// Headless gate: never blocks, always yields `None`.
    pub fn none() -> Self {
        Self { inner: None }
    }

    /// Emit an `OptionsRequest` event, then block until the user answers.
    /// Returns the chosen text (selected option or typed answer), or `None`
    /// when the prompt was dismissed.
    pub async fn ask(
        &self,
        prompt: &str,
        options: &[String],
        emit: &impl Fn(AgentEvent),
    ) -> Option<String> {
        let Some(rx) = &self.inner else {
            return None;
        };
        emit(AgentEvent::OptionsRequest {
            prompt: prompt.to_string(),
            options: options.to_vec(),
        });
        rx.lock().await.recv().await
    }
}

/// Bundle of interactive UI channels handed to `run_turn`.
#[derive(Clone, Debug)]
pub struct Interactivity {
    pub approval: ApprovalGate,
    pub options: OptionsGate,
}

impl Interactivity {
    /// Headless: no interactive approval, no option prompts.
    pub fn none() -> Self {
        Self {
            approval: ApprovalGate::none(),
            options: OptionsGate::none(),
        }
    }

    /// Fully interactive: approval + options wired to the UI.
    pub fn new(approval: ApprovalGate, options: OptionsGate) -> Self {
        Self { approval, options }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeAgentConfig {
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    pub max_turns: u32,
    pub system_prompt: String,
    pub stream: bool,
    pub summarize_threshold: usize,
    pub context_window: usize,
    /// When true, destructive shell commands never require interactive approval.
    pub full_auto: bool,
    /// "ask" | "allow" | "plan".
    pub permission_mode: String,
    /// Accumulated cost in USD for the current session.
    pub total_cost: f64,
}

impl From<&ForgeConfig> for RuntimeAgentConfig {
    fn from(config: &ForgeConfig) -> Self {
        let permission_mode = match &config.agent.permission_mode {
            Some(m) if m == "plan" => "plan".to_string(),
            Some(m) => m.clone(),
            None if config.agent.full_auto => "allow".to_string(),
            None => "allow".to_string(),
        };
        Self {
            model: config.agent.model.clone(),
            temperature: config.agent.temperature,
            max_tokens: config.agent.max_tokens,
            max_turns: config.agent.max_turns,
            system_prompt: config.agent.system_prompt.clone(),
            stream: true,
            summarize_threshold: config.session.summarize_threshold,
            context_window: config.session.context_window,
            full_auto: config.agent.full_auto,
            permission_mode,
            total_cost: 0.0,
        }
    }
}

pub struct Agent {
    provider: Arc<dyn LlmProvider>,
    tools: Arc<ToolRegistry>,
    config: RwLock<RuntimeAgentConfig>,
    hooks: Arc<HookRegistry>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        tools: Arc<ToolRegistry>,
        config: RuntimeAgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            config: RwLock::new(config),
            hooks: Arc::new(HookRegistry::new()),
        }
    }

    pub fn from_forge_config(config: &ForgeConfig, tools: Arc<ToolRegistry>) -> Self {
        let provider = Arc::new(ProviderRouter::from_config(config)) as Arc<dyn LlmProvider>;
        Self::new(provider, tools, RuntimeAgentConfig::from(config))
    }

    pub fn hooks(&self) -> Arc<HookRegistry> {
        self.hooks.clone()
    }

    pub fn set_model(&self, model: String) {
        self.config.write().model = model;
    }

    /// Select the provider request mode for the next turn.
    pub fn set_stream(&self, stream: bool) {
        self.config.write().stream = stream;
    }

    pub fn model(&self) -> String {
        self.config.read().model.clone()
    }

    /// Name of the provider that would serve the current model (for the status bar).
    pub fn provider_name(&self) -> String {
        let model = self.model();
        self.provider.provider_name_for_model(&model)
    }

    pub fn full_auto(&self) -> bool {
        self.config.read().full_auto
    }

    pub fn permission_mode(&self) -> String {
        self.config.read().permission_mode.clone()
    }

    pub fn set_permission_mode(&self, mode: &str) {
        self.config.write().permission_mode = mode.to_string();
    }

    pub fn pricing(&self) -> Option<(f64, f64)> {
        crate::pricing::price_per_1m(&self.config.read().model)
    }

    pub fn total_cost(&self) -> f64 {
        self.config.read().total_cost
    }

    fn add_cost(&self, input_tokens: u64, output_tokens: u64) {
        if let Some(cost) =
            crate::pricing::cost_for(&self.config.read().model, input_tokens, output_tokens)
        {
            self.config.write().total_cost += cost;
        }
    }

    pub fn context_window(&self) -> usize {
        self.config.read().context_window
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tools.names()
    }

    pub fn restrict_to_workspace(&self) -> bool {
        self.tools.restrict_to_workspace()
    }

    pub fn toggle_restrict_to_workspace(&self) -> bool {
        self.tools.toggle_restrict_to_workspace()
    }

    pub async fn run_turn(
        &self,
        session: &mut Session,
        user_message: String,
        event_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
        interactivity: Interactivity,
    ) -> Result<()> {
        let emit = |event: AgentEvent| {
            if let Some(tx) = &event_tx {
                let _ = tx.send(event);
            }
        };

        let cfg = self.config.read().clone();

        if session.messages.is_empty() {
            session.messages.push(Message::System {
                content: cfg.system_prompt.clone(),
            });
        }

        sanitize_tool_history(&mut session.messages);
        session.messages.push(Message::User {
            content: user_message.clone(),
        });
        session.set_title_from_message(&user_message);

        // Durable long-running / polling goals (persist across turns & resume).
        if crate::long_running::is_stop_long_running_request(&user_message) {
            if let Some(goal) = session.long_running_goal.as_mut() {
                goal.cancelled = true;
                goal.paused = false;
            }
            let output = "Stopped the long-running poll/fix loop.".to_string();
            session.messages.push(Message::Assistant {
                content: Some(output.clone()),
                tool_calls: None,
            });
            session.touch();
            emit(AgentEvent::ContentDelta { text: output });
            emit(AgentEvent::Done);
            return Ok(());
        }
        if let Some(goal) = crate::long_running::parse_long_running_goal(&user_message, Utc::now())
        {
            session.long_running_goal = Some(goal);
            session.messages.push(Message::System {
                content: format!(
                    "A durable long-running goal is now active until {}. Poll interval {}s. \
                     Persist this goal across turns. After each cycle: check status → if failing investigate/fix/retry → if green confirm. \
                     Do not go idle while the goal is active unless ask_options is required. \
                     User can stop with /stop or “stop polling”.",
                    session
                        .long_running_goal
                        .as_ref()
                        .map(|g| g.ends_at.to_rfc3339())
                        .unwrap_or_default(),
                    session
                        .long_running_goal
                        .as_ref()
                        .map(|g| g.poll_interval_secs)
                        .unwrap_or(180)
                ),
            });
        } else if let Some(goal) = session.long_running_goal.as_mut() {
            let now = Utc::now();
            if goal.cancelled || goal.is_expired(now) {
                // leave in place for status, but do not inject cycle contract
            } else if !user_message.starts_with("[long-running poll cycle") {
                // User sent a mid-loop instruction: keep goal, unpause if they continue work.
                goal.paused = false;
            }
        }
        if let Some(goal) = session.long_running_goal.as_mut() {
            let now = Utc::now();
            if goal.is_active(now) && user_message.starts_with("[long-running poll cycle") {
                goal.cycle = goal.cycle.saturating_add(1);
                goal.last_check_at = Some(now);
                session.messages.push(Message::System {
                    content: format!(
                        "Long-running poll cycle {}. Goal still active until {}. \
                         Check target status first. If failing, continue investigate→fix→verify. \
                         If green, say so clearly. If blocked, ask_options and the loop will pause.",
                        goal.cycle,
                        goal.ends_at.format("%Y-%m-%d %H:%M UTC")
                    ),
                });
            }
        }

        // Ambiguous bug reports: ask for evidence instead of inventing a fix.
        if is_vague_bug_request(&user_message) {
            let output = "I need a clarifying detail before changing code. Which bug should I fix — please share a failing test, compiler/clippy error, panic/stack trace, or the expected versus actual behavior?".to_string();
            session.messages.push(Message::Assistant {
                content: Some(output.clone()),
                tool_calls: None,
            });
            session.touch();
            emit(AgentEvent::ContentDelta {
                text: output.clone(),
            });
            emit(AgentEvent::Done);
            return Ok(());
        }

        if is_gitlab_merge_request_request(&user_message) {
            let url = extract_gitlab_url(&user_message)
                .unwrap_or_default()
                .to_string();
            let result = self
                .tools
                .execute(
                    "gitlab_merge_request_status",
                    serde_json::json!({"url": url}),
                )
                .await;
            let (output, is_error) = match result {
                Ok(value) => (value.output, value.is_error),
                Err(error) => (format!("blocked: {error}"), true),
            };
            emit(AgentEvent::ToolCallStart {
                name: "gitlab_merge_request_status".into(),
                arguments: "{redacted}".into(),
            });
            emit(AgentEvent::ToolCallEnd {
                name: "gitlab_merge_request_status".into(),
                output: if is_error {
                    "GitLab merge-request lookup blocked.".into()
                } else {
                    "GitLab merge-request lookup completed.".into()
                },
                is_error,
            });
            session.messages.push(Message::Assistant {
                content: Some(output.clone()),
                tool_calls: None,
            });
            session.touch();
            emit(AgentEvent::ContentDelta {
                text: output.clone(),
            });

            // Status-only questions stop here. Goal language ("work on", "make
            // tests pass", …) continues into the normal tool loop.
            if !is_goal_oriented_request(&user_message) {
                emit(AgentEvent::Done);
                return Ok(());
            }

            session.task = Some(TaskRunState::code_change(user_message.clone()));
            session.messages.push(Message::System {
                content: goal_continuation_contract(&user_message),
            });
            // Fall through to the LLM loop with status as seeded evidence.
        }

        // Skip these short-circuits when an MR goal seed already started the turn.
        let mr_goal_seeded = is_gitlab_merge_request_request(&user_message)
            && is_goal_oriented_request(&user_message);

        // Follow-ups like "use the token from bashrc and retry" must not re-enter
        // the investigate short-circuit or keep a stale investigation lock.
        if !mr_goal_seeded && is_gitlab_followup_request(&user_message) {
            if let Some(task) = session.task.as_mut() {
                if task.is_gitlab_investigation() {
                    task.status = TaskStatus::Complete;
                    task.blocker = None;
                }
            }
            session.messages.push(Message::System {
                content: "The user gave a new GitLab follow-up (token/retry/rerun). Treat it as the current goal. \
                     Use credential_status, gitlab_retry_job, or gitlab_retry_pipeline with confirmation. \
                     Prefer acting with available credentials over telling the user to click Retry. \
                     If something is blocked, explain why once and ask_options for the next step."
                    .into(),
            });
            // Fall through to the normal LLM tool loop.
        } else if !mr_goal_seeded && is_gitlab_failure_request(&user_message) {
            let url = extract_gitlab_url(&user_message)
                .map(|s| s.to_string())
                .or_else(|| extract_last_gitlab_url_from_messages(&session.messages))
                .unwrap_or_default();
            let goal = is_goal_oriented_request(&user_message);
            // Goal-oriented CI work uses the code-change contract so shell/edit
            // tools stay available after the seeded investigation.
            session.task = Some(if goal {
                TaskRunState::code_change(user_message.clone())
            } else {
                TaskRunState::gitlab(user_message.clone())
            });
            if url.is_empty() {
                let output = format!(
                    "I need a GitLab target to investigate.\n\n\
                     Provide one of:\n\
                     - an HTTPS pipeline URL (`…/-/pipelines/<id>`)\n\
                     - an HTTPS job URL (`…/-/jobs/<id>`)\n\
                     - `project_path` + `pipeline_id` or `job_id`\n\n\
                     If you already have a failure report in this session, ask me to retry that job/pipeline with your GitLab token instead of clicking Retry in the browser."
                );
                if let Some(task) = session.task.as_mut() {
                    task.status = TaskStatus::NeedsUserInput;
                    task.blocker = Some(output.clone());
                }
                session.messages.push(Message::Assistant {
                    content: Some(output.clone()),
                    tool_calls: None,
                });
                emit(AgentEvent::ContentDelta { text: output });
                emit(AgentEvent::Done);
                return Ok(());
            }
            let arguments = serde_json::json!({"url": url});
            emit(AgentEvent::ToolCallStart {
                name: "gitlab_investigate_failed_jobs".into(),
                arguments: arguments.to_string(),
            });
            let result = self
                .tools
                .execute("gitlab_investigate_failed_jobs", arguments)
                .await;
            let (output, is_error) = match result {
                Ok(value) => (value.output, value.is_error),
                Err(error) => (error.to_string(), true),
            };
            let tool_summary = if is_error {
                "GitLab investigation blocked; see the final report.".to_string()
            } else {
                "GitLab investigation completed; evidence is in the final report.".to_string()
            };
            emit(AgentEvent::ToolCallEnd {
                name: "gitlab_investigate_failed_jobs".into(),
                output: tool_summary,
                is_error,
            });
            if let Some(task) = session.task.as_mut() {
                if !goal {
                    if is_error || output.starts_with("blocked:") {
                        task.block("credential", output.clone());
                    } else {
                        for id in ["credential", "pipelines", "jobs", "traces"] {
                            task.satisfy(
                                id,
                                "gitlab_investigate_failed_jobs",
                                output.lines().take(2).collect::<Vec<_>>().join("; "),
                            );
                        }
                        task.complete();
                    }
                }
            }
            let report = if is_error || output.starts_with("blocked:") {
                format!(
                    "GitLab investigation could not finish.\n\n{output}\n\n\
                     I will not keep repeating this. Tell me how to proceed (paste a URL, fix the token, or ask to retry a known job)."
                )
            } else {
                // Tool output is already a human-readable markdown report.
                output.clone()
            };
            // This deterministic workflow did not originate from an LLM tool call.
            // Persist only the synthesized assistant report; an orphan Tool message would
            // violate OpenAI-compatible provider protocol on the next turn.
            session.messages.push(Message::Assistant {
                content: Some(report.clone()),
                tool_calls: None,
            });
            session.touch();
            emit(AgentEvent::ContentDelta {
                text: report.clone(),
            });

            if goal && !(is_error || output.starts_with("blocked:")) {
                session.messages.push(Message::System {
                    content: goal_continuation_contract(&user_message),
                });
                // Fall through: keep working toward the user's goal.
            } else {
                emit(AgentEvent::Done);
                return Ok(());
            }
        }

        if !mr_goal_seeded
            && session.task.is_none()
            && (is_code_change_request(&user_message) || is_goal_oriented_request(&user_message))
        {
            session.task = Some(TaskRunState::code_change(user_message.clone()));
            session.messages.push(Message::System {
                content: goal_continuation_contract(&user_message),
            });
        }

        if estimate_tokens(&session.messages) > cfg.summarize_threshold {
            session.messages = summarize_messages(&session.messages, 20);
        }

        for turn in 0..cfg.max_turns {
            compact_for_context(&mut session.messages, cfg.context_window);
            emit(AgentEvent::TurnStart { turn });
            self.hooks.emit(&HookContext {
                phase: HookPhase::TurnStart,
                tool_name: None,
                arguments: None,
                output: None,
                is_error: None,
                turn: Some(turn),
            });

            let request = ChatRequest {
                model: cfg.model.clone(),
                messages: session.messages.clone(),
                tools: self.tools.definitions(),
                temperature: cfg.temperature,
                max_tokens: cfg.max_tokens,
                stream: cfg.stream,
            };

            let response = if cfg.stream {
                self.run_streaming(&request, &emit).await?
            } else {
                self.chat_with_retry(&request, &emit).await?
            };

            session.total_tokens += response.usage.total_tokens as u64;
            self.add_cost(
                response.usage.prompt_tokens as u64,
                response.usage.completion_tokens as u64,
            );
            emit(AgentEvent::TokenUsage {
                prompt: response.usage.prompt_tokens,
                completion: response.usage.completion_tokens,
                total: response.usage.total_tokens,
            });

            let Message::Assistant {
                content,
                tool_calls,
            } = response.message
            else {
                emit(AgentEvent::Error {
                    message: "unexpected non-assistant response".into(),
                });
                break;
            };

            session.messages.push(Message::Assistant {
                content: content.clone(),
                tool_calls: tool_calls.clone(),
            });

            let calls = match tool_calls {
                Some(c) if !c.is_empty() => c,
                _ => {
                    if let Some(task) = &session.task {
                        if task.status == TaskStatus::Active {
                            let pending = task
                                .pending()
                                .iter()
                                .map(|c| c.description.as_str())
                                .collect::<Vec<_>>()
                                .join("; ");
                            session.messages.push(Message::System {
                                content: format!(
                                    "Do not stop: the user's goal is not verified yet. Remaining criteria: {pending}. \
                                     Continue with the next tool action (investigate logs/code, edit, verify). \
                                     If genuinely blocked, call ask_options with a clear question — never go idle after only a status or lookup."
                                ),
                            });
                            emit(AgentEvent::TurnEnd { turn });
                            continue;
                        }
                    }
                    emit(AgentEvent::TurnEnd { turn });
                    break;
                }
            };

            let call_metadata = calls
                .iter()
                .map(|call| {
                    (
                        call.id.clone(),
                        call.function.name.clone(),
                        call.function.arguments.clone(),
                    )
                })
                .map(|(id, name, arguments)| (id, (name, arguments)))
                .collect::<std::collections::HashMap<_, _>>();
            let tool_results = self
                .execute_tools_concurrent(&calls, &emit, &interactivity, session)
                .await;
            for (call_id, raw_output, is_error) in tool_results {
                let output = redact_secrets(&raw_output);
                if let Some(task) = session.task.as_mut() {
                    if task.status == TaskStatus::Active {
                        if let Some((name, arguments)) = call_metadata.get(&call_id) {
                            record_code_change_evidence(task, name, arguments, &output, is_error);
                            if is_error {
                                task.consecutive_no_progress_turns += 1;
                                task.record_recovery(
                                    "tool failed",
                                    format!("inspect the failure before retrying {name}"),
                                );
                                if task.consecutive_no_progress_turns >= 2 {
                                    task.status = TaskStatus::NeedsUserInput;
                                    task.blocker = Some("Repeated tool failures; user direction is required before another retry.".into());
                                }
                            }
                        }
                    }
                }
                if let Some(task) = session.task.as_mut() {
                    if task.status == TaskStatus::Active
                        && (output.contains("failed_scheduled_pipelines:")
                            || output.starts_with("blocked:"))
                    {
                        if output.starts_with("blocked:") {
                            task.block("credential", output.clone());
                        } else {
                            for id in ["credential", "pipelines", "jobs", "traces"] {
                                task.satisfy(
                                    id,
                                    "gitlab_investigate_failed_jobs",
                                    output.lines().take(2).collect::<Vec<_>>().join("; "),
                                );
                            }
                            task.complete();
                        }
                    }
                }
                let content = if is_error {
                    format!("[tool_error]\n{output}")
                } else {
                    output
                };
                session.messages.push(Message::Tool {
                    tool_call_id: call_id,
                    content,
                });
            }

            emit(AgentEvent::TurnEnd { turn });
            self.hooks.emit(&HookContext {
                phase: HookPhase::TurnEnd,
                tool_name: None,
                arguments: None,
                output: None,
                is_error: None,
                turn: Some(turn),
            });
        }

        if let Some(task) = session.task.as_mut() {
            if task.status == TaskStatus::Active {
                let pending = task
                    .pending()
                    .iter()
                    .map(|criterion| criterion.description.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                let message = format!("Task blocked: the turn limit was reached before required evidence was collected: {pending}");
                task.block("verification", message.clone());
                session.messages.push(Message::Assistant {
                    content: Some(message.clone()),
                    tool_calls: None,
                });
                emit(AgentEvent::ContentDelta { text: message });
            }
        }
        session.touch();
        emit(AgentEvent::Done);
        Ok(())
    }

    /// Replace older messages with an LLM-generated summary, keeping recent context.
    /// Returns the summary text, or `None` when the conversation is too short to compact.
    pub async fn compact(&self, session: &mut Session) -> Result<Option<String>> {
        const KEEP_RECENT: usize = 10;
        if session.messages.len() <= KEEP_RECENT + 1 {
            return Ok(None);
        }

        let cfg = self.config.read().clone();

        // Walk the split back until `older` ends on a non-tool message so the
        // summarization request is always well-formed (no orphan tool results).
        let mut split = session.messages.len().saturating_sub(KEEP_RECENT);
        while split > 0 && matches!(session.messages.get(split - 1), Some(Message::Tool { .. })) {
            split -= 1;
        }

        let older = session.messages[..split].to_vec();
        let recent = session.messages[split..].to_vec();

        // Preserve the leading system prompt; summarize everything after it.
        let (prefix, to_summarize) = match older.split_first() {
            Some((Message::System { .. }, rest)) => (older[..1].to_vec(), rest.to_vec()),
            _ => (Vec::new(), older.clone()),
        };
        if to_summarize.is_empty() {
            return Ok(None);
        }

        let summary = match self.summarize_with_llm(&to_summarize, &cfg).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "LLM compact failed; falling back to truncation");
                summarize_messages(&to_summarize, 0)
                    .into_iter()
                    .find_map(|m| match m {
                        Message::System { content } => Some(content),
                        _ => None,
                    })
                    .unwrap_or_else(|| "[summary unavailable]".into())
            }
        };

        session.messages = prefix;
        session.messages.push(Message::System {
            content: format!("Summary of earlier conversation:\n{summary}"),
        });
        session.messages.extend(recent);
        session.touch();
        Ok(Some(summary))
    }

    async fn summarize_with_llm(
        &self,
        messages: &[Message],
        cfg: &RuntimeAgentConfig,
    ) -> Result<String> {
        let mut req_messages = messages.to_vec();
        req_messages.push(Message::User {
            content: "Summarize the conversation above for a follow-up task. \
                      Keep: goals, decisions, file paths, error states, and unfinished work. \
                      Output only the summary."
                .into(),
        });
        let request = ChatRequest {
            model: cfg.model.clone(),
            messages: req_messages,
            tools: vec![],
            temperature: 0.2,
            max_tokens: 2000,
            stream: false,
        };
        let resp = self
            .provider
            .chat(request)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        match resp.message {
            Message::Assistant {
                content: Some(c), ..
            } if !c.is_empty() => Ok(c),
            _ => Err(anyhow::anyhow!("summarization returned empty response")),
        }
    }

    /// Actions that deserve a human checkpoint before running.
    fn requires_approval(&self, call: &ToolCall) -> bool {
        if matches!(
            call.function.name.as_str(),
            "gitlab_retry_job" | "gitlab_retry_pipeline"
        ) {
            return true;
        }
        if call.function.name != "shell" {
            return false;
        }
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
        let command = args["command"].as_str().unwrap_or("");
        is_destructive_command(command)
    }

    /// Tools that only read the codebase / session; always allowed in "plan" mode.
    fn is_read_only_tool(name: &str) -> bool {
        matches!(
            name,
            "read_file"
                | "list_dir"
                | "grep"
                | "glob"
                | "project_index"
                | "search_codebase"
                | "code_outline"
                | "read_skill"
                | "git_status"
                | "git_diff"
                | "git_log"
        )
    }

    async fn execute_tools_concurrent(
        &self,
        calls: &[ToolCall],
        emit: &impl Fn(AgentEvent),
        interactivity: &Interactivity,
        session: &mut Session,
    ) -> Vec<(String, String, bool)> {
        let mut handles = Vec::with_capacity(calls.len());
        let mut results = Vec::with_capacity(calls.len());
        let mut last_sandbox_block: Option<String> = None;

        for call in calls {
            let name = call.function.name.clone();
            let args_str = call.function.arguments.clone();
            let call_id = call.id.clone();

            // Interactive tools are handled inline (they may block on the UI).
            if name == "ask_options" {
                let outcome = self
                    .execute_options_call(call, &args_str, emit, &interactivity.options)
                    .await;
                let output = outcome.0;
                let is_error = outcome.1;
                emit(AgentEvent::ToolCallEnd {
                    name: name.clone(),
                    output: output.clone(),
                    is_error,
                });
                results.push((call_id, output, is_error));
                continue;
            }
            if name == "todo" {
                emit(AgentEvent::ToolCallStart {
                    name: name.clone(),
                    arguments: args_str.clone(),
                });
                let output = self.execute_todo_call(call, emit, session).await;
                emit(AgentEvent::ToolCallEnd {
                    name: name.clone(),
                    output: output.clone(),
                    is_error: false,
                });
                results.push((call_id, output, false));
                continue;
            }

            // GitLab investigation tasks lock out raw shell/HTTP, but allow the
            // dedicated GitLab + credential + ask_options tools (including retry).
            if session
                .task
                .as_ref()
                .map(|task| {
                    task.status == TaskStatus::Active && task.is_gitlab_investigation()
                })
                .unwrap_or(false)
                && !is_gitlab_task_allowed_tool(&name)
            {
                let output = format!(
                    "[task contract] During a GitLab investigation, use gitlab_investigate_failed_jobs, \
                     gitlab_retry_job, gitlab_retry_pipeline, credential_status, or ask_options — not `{name}`.\n\
                     Next: call one of those tools, or ask_options if you need the user to choose."
                );
                emit(AgentEvent::ToolCallEnd {
                    name,
                    output: output.clone(),
                    is_error: true,
                });
                results.push((call_id, output, true));
                continue;
            }

            let plan_mode = self.config.read().permission_mode == "plan";
            let permission_mode = self.config.read().permission_mode.clone();
            // Retry tools always need confirmation, even in "allow" mode.
            let force_retry_approval = matches!(
                name.as_str(),
                "gitlab_retry_job" | "gitlab_retry_pipeline"
            );
            let needs_check = if force_retry_approval {
                true
            } else if plan_mode {
                !Self::is_read_only_tool(&name)
            } else if permission_mode == "allow" {
                false
            } else {
                self.requires_approval(call)
            };

            if needs_check {
                let allowed = interactivity.approval.ask(&name, &args_str, emit).await;

                if !allowed {
                    let output = if plan_mode {
                        "[plan] proposal not approved; execution skipped.".to_string()
                    } else {
                        "Command was not approved by the user; execution skipped.".to_string()
                    };
                    emit(AgentEvent::ToolCallEnd {
                        name,
                        output: output.clone(),
                        is_error: true,
                    });
                    results.push((call_id, output, true));
                    continue;
                }
            }

            emit(AgentEvent::ToolCallStart {
                name: name.clone(),
                arguments: args_str.clone(),
            });

            let args: Value = serde_json::from_str(&args_str).unwrap_or(Value::Null);
            self.hooks.emit(&HookContext::pre_tool(&name, args.clone()));

            let tools = self.tools.clone();
            let hooks = self.hooks.clone();
            let name_for_task = name.clone();

            handles.push(tokio::spawn(async move {
                let result = tools.execute(&name_for_task, args).await;
                let (output, is_error) = match result {
                    Ok(r) => (r.output, r.is_error),
                    Err(e) => (e.to_string(), true),
                };
                hooks.emit(&HookContext::post_tool(
                    &name_for_task,
                    output.clone(),
                    is_error,
                ));
                (call_id, name_for_task, output, is_error)
            }));
        }

        for handle in handles {
            match handle.await {
                Ok((call_id, name, mut output, is_error)) => {
                    if is_error && is_sandbox_block_message(&output) {
                        let key = output.lines().next().unwrap_or(output.as_str()).to_string();
                        if last_sandbox_block.as_ref() == Some(&key) {
                            output =
                                "(repeated) same sandbox block — try a workspace-relative path or an allow-listed tool"
                                    .into();
                        } else {
                            last_sandbox_block = Some(key);
                        }
                    }
                    emit(AgentEvent::ToolCallEnd {
                        name,
                        output: output.clone(),
                        is_error,
                    });
                    results.push((call_id, output, is_error));
                }
                Err(e) => {
                    emit(AgentEvent::Error {
                        message: format!("tool task panicked: {e}"),
                    });
                }
            }
        }
        results
    }

    /// Interactive `ask_options` tool call: emit an `OptionsRequest`, wait for
    /// the user's choice, and return it as the tool result.
    async fn execute_options_call(
        &self,
        call: &ToolCall,
        args_str: &str,
        emit: &impl Fn(AgentEvent),
        options: &OptionsGate,
    ) -> (String, bool) {
        emit(AgentEvent::ToolCallStart {
            name: call.function.name.clone(),
            arguments: args_str.to_string(),
        });

        let args: Value = serde_json::from_str(args_str).unwrap_or(Value::Null);
        let prompt = args["prompt"]
            .as_str()
            .unwrap_or("Choose an option")
            .to_string();
        let options_list: Vec<String> = args["options"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|o| o.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        if options_list.is_empty() {
            return ("[ask_options] no options provided".to_string(), true);
        }

        match options.ask(&prompt, &options_list, emit).await {
            Some(choice) => (choice, false),
            None => (
                "[ask_options] prompt dismissed; pick one yourself".to_string(),
                false,
            ),
        }
    }

    /// Interactive `todo` tool call: apply the operation to `session.todos`,
    /// emit a `TodoUpdate` snapshot, and return a short confirmation.
    async fn execute_todo_call(
        &self,
        call: &ToolCall,
        emit: &impl Fn(AgentEvent),
        session: &mut Session,
    ) -> String {
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
        let op = args["op"].as_str().unwrap_or("add").to_string();
        let text = args["text"].as_str().unwrap_or("").trim().to_string();
        let id = args["id"].as_str().unwrap_or("").to_string();

        let summary = match op.as_str() {
            "add" if !text.is_empty() => {
                let item = crate::session::TodoItem::new(text.clone());
                session.todos.push(item);
                format!("todo added: {text}")
            }
            "complete" | "done" => {
                if let Some(item) = session.todos.iter_mut().find(|t| t.id == id) {
                    item.done = true;
                    format!("todo completed: {}", item.text)
                } else {
                    "todo not found".to_string()
                }
            }
            "reopen" => {
                if let Some(item) = session.todos.iter_mut().find(|t| t.id == id) {
                    item.done = false;
                    format!("todo reopened: {}", item.text)
                } else {
                    "todo not found".to_string()
                }
            }
            "remove" | "delete" => {
                let before = session.todos.len();
                session.todos.retain(|t| t.id != id);
                if session.todos.len() < before {
                    "todo removed".to_string()
                } else {
                    "todo not found".to_string()
                }
            }
            "update" => {
                let new_text = args["new_text"].as_str().unwrap_or("").trim();
                if let Some(item) = session.todos.iter_mut().find(|t| t.id == id) {
                    if !new_text.is_empty() {
                        item.text = new_text.to_string();
                        format!("todo updated: {new_text}")
                    } else {
                        "todo update needs new_text".to_string()
                    }
                } else {
                    "todo not found".to_string()
                }
            }
            "clear" => {
                let count = session.todos.len();
                session.todos.clear();
                format!("cleared {count} todos")
            }
            "list" => {
                if session.todos.is_empty() {
                    "no todos".to_string()
                } else {
                    let lines: Vec<String> = session
                        .todos
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            format!(
                                "{}. {} {}",
                                i + 1,
                                if t.done { "[x]" } else { "[ ]" },
                                t.text
                            )
                        })
                        .collect();
                    format!("todos:\n{}", lines.join("\n"))
                }
            }
            other => {
                format!("todo: unknown op '{other}' (add|complete|reopen|remove|update|clear|list)")
            }
        };

        emit(AgentEvent::TodoUpdate {
            items: session.todos.clone(),
        });
        summary
    }

    async fn chat_with_retry(
        &self,
        request: &ChatRequest,
        emit: &impl Fn(AgentEvent),
    ) -> Result<forge_provider::ChatResponse> {
        let mut last_err: Option<ProviderError> = None;
        for attempt in 0..MAX_RETRIES {
            match self.provider.chat(request.clone()).await {
                Ok(resp) => return Ok(resp),
                Err(e) if is_retriable(&e) && attempt + 1 < MAX_RETRIES => {
                    let rate_limited = is_rate_limited(&e);
                    let delay = retry_after_hint(&e)
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| backoff(attempt, rate_limited));
                    emit(AgentEvent::Retrying {
                        attempt: attempt + 1,
                        max_attempts: MAX_RETRIES,
                        retry_in_secs: delay.as_secs().max(1),
                        rate_limited,
                        error: e.to_string(),
                    });
                    last_err = Some(e);
                    tokio::time::sleep(delay).await;
                }
                Err(e) => {
                    let rate_limited = is_rate_limited(&e);
                    return Err(anyhow::anyhow!(humanize_provider_failure(
                        &e,
                        rate_limited,
                        attempt + 1
                    )));
                }
            }
        }
        let err = last_err.unwrap_or_else(|| ProviderError::Api("unknown".into()));
        Err(anyhow::anyhow!(humanize_provider_failure(
            &err,
            is_rate_limited(&err),
            MAX_RETRIES
        )))
    }

    async fn run_streaming(
        &self,
        request: &ChatRequest,
        emit: &impl Fn(AgentEvent),
    ) -> Result<forge_provider::ChatResponse> {
        let mut stream = None;
        let mut last_err: Option<ProviderError> = None;
        for attempt in 0..MAX_RETRIES {
            match self.provider.chat_stream(request.clone()).await {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) if is_retriable(&e) && attempt + 1 < MAX_RETRIES => {
                    let rate_limited = is_rate_limited(&e);
                    let delay = retry_after_hint(&e)
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| backoff(attempt, rate_limited));
                    emit(AgentEvent::Retrying {
                        attempt: attempt + 1,
                        max_attempts: MAX_RETRIES,
                        retry_in_secs: delay.as_secs().max(1),
                        rate_limited,
                        error: e.to_string(),
                    });
                    last_err = Some(e);
                    tokio::time::sleep(delay).await;
                }
                Err(e) => {
                    let rate_limited = is_rate_limited(&e);
                    return Err(anyhow::anyhow!(humanize_provider_failure(
                        &e,
                        rate_limited,
                        attempt + 1
                    )));
                }
            }
        }
        let mut stream = match stream {
            Some(s) => s,
            None => {
                let err = last_err.unwrap_or_else(|| ProviderError::Api("stream unavailable".into()));
                return Err(anyhow::anyhow!(humanize_provider_failure(
                    &err,
                    is_rate_limited(&err),
                    MAX_RETRIES
                )));
            }
        };

        let mut content = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut thinking = false;

        while let Some(event) = stream.next().await {
            match event {
                StreamEvent::ReasoningDelta(delta) => {
                    if !delta.is_empty() {
                        if !thinking {
                            thinking = true;
                            emit(AgentEvent::Thinking);
                        }
                        emit(AgentEvent::ThinkingDelta { text: delta });
                    }
                }
                StreamEvent::ContentDelta(delta) => {
                    if thinking {
                        thinking = false;
                        emit(AgentEvent::ThinkingEnd);
                    }
                    if !delta.is_empty() {
                        content.push_str(&delta);
                        emit(AgentEvent::ContentDelta { text: delta });
                    }
                }
                StreamEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                } => {
                    while tool_calls.len() <= index {
                        tool_calls.push(ToolCall {
                            id: String::new(),
                            call_type: "function".into(),
                            function: FunctionCall {
                                name: String::new(),
                                arguments: String::new(),
                            },
                        });
                    }
                    if let Some(id) = id {
                        tool_calls[index].id = id;
                    }
                    if let Some(name) = name {
                        tool_calls[index].function.name = name;
                    }
                    tool_calls[index]
                        .function
                        .arguments
                        .push_str(&arguments_delta);
                }
                StreamEvent::Done(resp) => {
                    if thinking {
                        emit(AgentEvent::ThinkingEnd);
                    }
                    let mut final_tool_calls = if tool_calls.is_empty() {
                        if let Message::Assistant {
                            tool_calls: Some(ref tc),
                            ..
                        } = resp.message
                        {
                            tc.clone()
                        } else {
                            Vec::new()
                        }
                    } else {
                        tool_calls
                    };

                    for (i, tc) in final_tool_calls.iter_mut().enumerate() {
                        if tc.id.is_empty() {
                            tc.id = format!("call_{}", i);
                        }
                    }

                    if content.is_empty() {
                        if let Message::Assistant {
                            content: Some(c), ..
                        } = resp.message.clone()
                        {
                            if !c.is_empty() {
                                emit(AgentEvent::ContentDelta { text: c.clone() });
                                content = c;
                            }
                        }
                    }

                    return Ok(forge_provider::ChatResponse {
                        message: Message::Assistant {
                            content: if content.is_empty() {
                                None
                            } else {
                                Some(content)
                            },
                            tool_calls: if final_tool_calls.is_empty() {
                                None
                            } else {
                                Some(final_tool_calls)
                            },
                        },
                        finish_reason: resp.finish_reason,
                        usage: resp.usage,
                    });
                }
                StreamEvent::Error(e) => {
                    emit(AgentEvent::Error { message: e.clone() });
                    return Err(anyhow::anyhow!(e));
                }
            }
        }

        for (i, tc) in tool_calls.iter_mut().enumerate() {
            if tc.id.is_empty() {
                tc.id = format!("call_{}", i);
            }
        }

        Ok(forge_provider::ChatResponse {
            message: Message::Assistant {
                content: if content.is_empty() {
                    None
                } else {
                    Some(content)
                },
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(tool_calls)
                },
            },
            finish_reason: Some("stop".into()),
            usage: forge_provider::TokenUsage::default(),
        })
    }
}

/// Keep tool results from exhausting a local model context window. Tool output
/// has already been emitted to the caller, so retaining a bounded prefix is
/// sufficient for the model's next decision and keeps headless runs usable.
fn compact_for_context(messages: &mut Vec<Message>, context_window: usize) {
    const MAX_TOOL_CHARS: usize = 12_000;
    for message in messages.iter_mut() {
        if let Message::Tool { content, .. } = message {
            if content.len() > MAX_TOOL_CHARS {
                content.truncate(MAX_TOOL_CHARS);
                content.push_str("\n[tool output truncated in conversation context]");
            }
        }
    }

    let budget = context_window.saturating_mul(3) / 4;
    if estimate_tokens(messages) > budget {
        *messages = summarize_messages(messages, 8);
    }
}

/// Whether a shell command is destructive enough to warrant a confirmation.
fn is_destructive_command(command: &str) -> bool {
    let first = command.split_whitespace().next().unwrap_or("");
    let base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    match base {
        "rm" | "dd" | "mkfs" | "mkfs.ext4" | "mkfs.xfs" | "shutdown" | "reboot" | "halt"
        | "poweroff" | "sudo" | "kill" | "killall" | "pkill" => return true,
        _ => {}
    }
    let lower = command.to_lowercase();
    lower.contains("git reset --hard")
        || lower.contains("git clean -f")
        || lower.contains("git push --force")
        || lower.contains("git checkout --")
        || lower.contains("drop table")
        || lower.contains("truncate ")
        || lower.contains("chmod 777")
        || lower.contains("> /dev/sd")
}

fn is_gitlab_followup_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    let retry = lower.contains("retry")
        || lower.contains("re-run")
        || lower.contains("rerun")
        || lower.contains("run again")
        || lower.contains("run the same")
        || lower.contains("retrigger");
    let token = lower.contains("token")
        || lower.contains("bashrc")
        || lower.contains("credential")
        || lower.contains("gl_token")
        || lower.contains("gitlab_token");
    let gitlabish = lower.contains("gitlab")
        || lower.contains("pipeline")
        || lower.contains("job")
        || lower.contains("ci ");
    (retry || token) && gitlabish
}

/// Deterministic investigate path: user is asking why CI failed / to investigate.
/// Follow-ups about tokens/retry are excluded so they reach the LLM tool loop.
fn is_gitlab_failure_request(text: &str) -> bool {
    if is_gitlab_followup_request(text) {
        return false;
    }
    let lower = text.to_lowercase();
    let has_url = extract_gitlab_url(text).is_some();
    let investigate = lower.contains("investigat")
        || lower.contains("why did")
        || lower.contains("what failed")
        || lower.contains("root cause")
        || lower.contains("look into")
        || lower.contains("check the")
        || lower.contains("analyze");
    let failure = lower.contains("fail")
        || lower.contains("broken")
        || lower.contains("error")
        || lower.contains("red");
    let ci = lower.contains("pipeline")
        || lower.contains("gitlab")
        || lower.contains("ci job")
        || lower.contains("ci/");
    // A pasted CI URL alone (or with failure wording) still triggers investigate.
    (has_url && (failure || ci || investigate)) || (investigate && ci) || (failure && ci && investigate)
}

fn is_gitlab_task_allowed_tool(name: &str) -> bool {
    matches!(
        name,
        "gitlab_investigate_failed_jobs"
            | "gitlab_retry_job"
            | "gitlab_retry_pipeline"
            | "credential_status"
            | "ask_options"
            | "todo"
    )
}

fn extract_gitlab_url(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find(|word| {
            word.starts_with("https://")
                && (word.contains("/-/pipelines/")
                    || word.contains("/-/jobs/")
                    || word.contains("/-/merge_requests/")
                    || word.contains("/-/"))
        })
        .map(|word| word.trim_matches(|c: char| ",.;)".contains(c)))
}

fn extract_last_gitlab_url_from_messages(messages: &[Message]) -> Option<String> {
    for message in messages.iter().rev() {
        let content = match message {
            Message::User { content }
            | Message::System { content }
            | Message::Tool { content, .. } => content.as_str(),
            Message::Assistant {
                content: Some(content),
                ..
            } => content.as_str(),
            Message::Assistant { content: None, .. } => continue,
        };
        if let Some(url) = extract_gitlab_url(content) {
            return Some(url.to_string());
        }
        for line in content.lines() {
            if let Some(url) = extract_gitlab_url(line) {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn is_vague_bug_request(text: &str) -> bool {
    let trimmed = text
        .to_lowercase()
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .to_string();
    matches!(
        trimmed.as_str(),
        "fix the bug"
            | "fix the bug in this project"
            | "fix it"
            | "fix this"
            | "fix a bug"
            | "there is a bug"
            | "fix"
            | "fix bugs"
            | "please fix the bug"
    )
}

fn is_goal_oriented_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    if is_vague_bug_request(&lower) {
        return false;
    }
    let work = lower.contains("work on")
        || lower.contains("keep going")
        || lower.contains("continue on")
        || lower.contains("drive ");
    let make_pass = (lower.contains("make ") || lower.contains("get "))
        && (lower.contains("pass")
            || lower.contains("green")
            || lower.contains("succeed")
            || lower.contains("working"));
    let fix = lower.contains("fix ")
        || lower.contains("repair ")
        || lower.contains("resolve ")
        || lower.contains("unblock");
    let land = lower.contains("land ")
        || lower.contains("get this merged")
        || lower.contains("merge this");
    work || make_pass || fix || land
}

fn goal_continuation_contract(goal: &str) -> String {
    format!(
        "User goal (autonomous task — not a one-shot lookup): {goal}\n\
         Plan: (1) investigate status/failed jobs/logs and related code, \
         (2) identify the concrete root cause, \
         (3) propose or apply a fix, \
         (4) verify with a focused test/build or CI check.\n\
         After every tool result, ask: is the user's goal achieved? If not, continue.\n\
         Only stop when the goal is verified done, or you are genuinely blocked and ask via ask_options \
         (or one precise question). Never stop after merely reporting MR/pipeline status."
    )
}

fn is_code_change_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    // Bare ambiguous asks should clarify first, not enter a forced edit contract.
    if is_vague_bug_request(&lower) {
        return false;
    }
    if is_goal_oriented_request(text) {
        return true;
    }
    [
        "fix ",
        "implement",
        "add ",
        "change ",
        "update ",
        "refactor",
        "stabil",
        "bug",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn record_code_change_evidence(
    task: &mut TaskRunState,
    name: &str,
    arguments: &str,
    output: &str,
    is_error: bool,
) {
    if is_error {
        return;
    }
    let summary = output
        .lines()
        .next()
        .unwrap_or("tool completed")
        .chars()
        .take(240)
        .collect::<String>();
    match name {
        "read_file" | "grep" | "glob" | "search_codebase" | "code_outline" | "project_index" => {
            task.satisfy("inspect", name, summary)
        }
        "write_file" | "edit_file" => task.satisfy("edit", name, summary),
        "git_diff" => task.satisfy("diff", name, summary),
        "run_tests" => {
            if verification_output_succeeded(output) {
                task.satisfy("verify", name, summary);
            }
        }
        "shell" => {
            let command = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|value| {
                    value
                        .get("command")
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_default()
                .to_lowercase();
            if [
                "test",
                "cargo check",
                "cargo build",
                "cargo clippy",
                "go build",
                "pytest",
                "npm run",
            ]
            .iter()
            .any(|needle| command.contains(needle))
                && verification_output_succeeded(output)
            {
                task.satisfy("verify", name, summary);
            }
        }
        _ => {}
    }
    task.complete();
}

/// Accept successful verification output. Avoid false negatives from phrases
/// like "0 failed" that contain the substring "fail".
fn verification_output_succeeded(output: &str) -> bool {
    let lower = output.to_lowercase();
    if lower.contains("exit_code: 0") || lower.contains("\"exit_code\":0") {
        return true;
    }
    if lower.contains("test result: ok") || lower.contains("finished `test`") {
        return true;
    }
    if lower.contains("finished `dev`") || lower.contains("finished release") {
        return true;
    }
    let failed_tests = lower.contains("failed;")
        && !lower.contains("0 failed")
        && !lower.contains("0 failed;");
    let errorish = lower.contains("error[")
        || lower.contains("error:")
        || lower.contains("panicked")
        || failed_tests;
    !errorish
}

fn is_gitlab_merge_request_request(text: &str) -> bool {
    text.contains("/-/merge_requests/")
}

fn redact_secrets(text: &str) -> String {
    let token = regex::Regex::new(r"(?:glpat-|ghp_|github_pat_)[A-Za-z0-9_\-]{8,}")
        .expect("valid token regex");
    token.replace_all(text, "[REDACTED_SECRET]").into_owned()
}

fn sanitize_tool_history(messages: &mut Vec<Message>) {
    use std::collections::HashSet;
    let mut valid = HashSet::new();
    messages.retain(|message| match message {
        Message::Assistant {
            tool_calls: Some(calls),
            ..
        } => {
            valid.extend(calls.iter().map(|call| call.id.clone()));
            true
        }
        Message::Tool { tool_call_id, .. } => valid.contains(tool_call_id),
        _ => true,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_errors_are_retriable_with_long_backoff() {
        let err = ProviderError::Api(
            "429 Too Many Requests: resource-exhausted Tokens per Minute".into(),
        );
        assert!(is_retriable(&err));
        assert!(is_rate_limited(&err));
        assert!(backoff(0, true) >= Duration::from_secs(15));
        assert!(backoff(1, true) >= Duration::from_secs(30));
        assert!(backoff(0, false) < Duration::from_secs(2));
    }

    #[test]
    fn token_retry_followup_is_not_forced_investigate() {
        let msg = "use the gitlab token from bashrc and retry the same pipeline again";
        assert!(is_gitlab_followup_request(msg));
        assert!(!is_gitlab_failure_request(msg));
        assert!(!is_gitlab_failure_request(
            "please click Retry on the GitLab job"
        ));
    }

    #[test]
    fn investigate_with_pipeline_url_still_matches() {
        let msg = "investigate this failed gitlab pipeline https://orahub.oci.oraclecorp.com/g/p/-/pipelines/19467132";
        assert!(is_gitlab_failure_request(msg));
        assert!(!is_gitlab_followup_request(msg));
    }

    #[test]
    fn extracts_last_gitlab_url_from_prior_assistant_report() {
        let messages = vec![
            Message::User {
                content: "look at the failure".into(),
            },
            Message::Assistant {
                content: Some(
                    "## Why\n- **Pipeline URL:**\n  https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/pipelines/19467132\n"
                        .into(),
                ),
                tool_calls: None,
            },
        ];
        let url = extract_last_gitlab_url_from_messages(&messages).unwrap();
        assert!(url.contains("/-/pipelines/19467132"));
    }

    #[test]
    fn gitlab_task_allows_retry_and_credential_tools() {
        assert!(is_gitlab_task_allowed_tool("gitlab_retry_job"));
        assert!(is_gitlab_task_allowed_tool("gitlab_retry_pipeline"));
        assert!(is_gitlab_task_allowed_tool("credential_status"));
        assert!(is_gitlab_task_allowed_tool("ask_options"));
        assert!(!is_gitlab_task_allowed_tool("shell"));
        assert!(!is_gitlab_task_allowed_tool("http_request"));
    }

    #[test]
    fn non_rate_api_errors_are_not_marked_rate_limited() {
        let err = ProviderError::Api("500 internal server error".into());
        assert!(is_retriable(&err));
        assert!(!is_rate_limited(&err));
    }

    #[test]
    fn retry_after_hint_is_parsed_from_api_error() {
        let err = ProviderError::Api("429: Too many tokens retry_after=42".into());
        assert_eq!(retry_after_hint(&err), Some(42));
        assert!(humanize_provider_failure(&err, true, 6).contains("Rate limited"));
    }

    #[test]
    fn sandbox_block_detector_matches_new_messages() {
        assert!(is_sandbox_block_message(
            "blocked: path escapes workspace (/tmp/x). Use a path under the current workspace."
        ));
        assert!(is_sandbox_block_message(
            "blocked: command not allowed (rm). Prefer read_file/search/git tools, or ask for approval."
        ));
        assert!(!is_sandbox_block_message("exit_code: 1\n--- stdout ---\n"));
    }

    #[test]
    fn vague_fix_the_bug_is_not_auto_contracted() {
        assert!(is_vague_bug_request("Fix the bug in this project."));
        assert!(!is_code_change_request("Fix the bug in this project."));
        assert!(!is_code_change_request("fix the bug"));
        assert!(is_code_change_request(
            "Fix the compile error in src/lib.rs namee typo"
        ));
    }

    #[test]
    fn work_on_mr_to_make_tests_pass_continues_past_status() {
        let msg = "work on these to make sidb tests pass https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/merge_requests/1117";
        assert!(is_gitlab_merge_request_request(msg));
        assert!(is_goal_oriented_request(msg));
        assert!(is_code_change_request(msg));
        let contract = goal_continuation_contract(msg);
        assert!(contract.contains("Never stop after merely reporting"));
        assert!(contract.contains("investigate"));
    }

    #[test]
    fn bare_mr_status_lookup_is_not_goal_oriented() {
        let msg = "what's the status of https://orahub.oci.oraclecorp.com/g/p/-/merge_requests/1117";
        assert!(is_gitlab_merge_request_request(msg));
        assert!(!is_goal_oriented_request(msg));
    }

    #[test]
    fn verification_accepts_zero_failed_phrasing() {
        assert!(verification_output_succeeded(
            "test result: ok. 2 passed; 0 failed; 0 ignored"
        ));
        assert!(!verification_output_succeeded(
            "test result: FAILED. 1 passed; 1 failed; 0 ignored"
        ));
    }
}
