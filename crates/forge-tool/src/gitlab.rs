use crate::{
    analyze::{analyze_failure_text, clean_ci_line},
    Tool, ToolError, ToolResult,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{env, fs};

// Keep enough complete trace to find the first actionable error, but never render it raw.
const MAX_TRACE: usize = 1_048_576;

#[derive(Debug, Clone)]
struct CveFinding {
    id: String,
    package: String,
    installed: String,
    fixed: String,
    severity: String,
}

fn extract_cve_findings(text: &str) -> Vec<CveFinding> {
    let re = regex::Regex::new(
        r"(?i)\b(CRITICAL|HIGH|MEDIUM|LOW)\s+(CVE-\d{4}-\d+)\s+package=(\S+)\s+installed=(\S+)\s+fixed=([^\n|]+)",
    )
    .expect("valid CVE regex");
    let mut out = Vec::new();
    for line in text.lines() {
        let cleaned = clean_ci_line(line);
        if let Some(caps) = re.captures(&cleaned) {
            out.push(CveFinding {
                severity: caps.get(1).map(|m| m.as_str().to_uppercase()).unwrap_or_default(),
                id: caps.get(2).map(|m| m.as_str().to_string()).unwrap_or_default(),
                package: caps.get(3).map(|m| m.as_str().to_string()).unwrap_or_default(),
                installed: caps.get(4).map(|m| m.as_str().to_string()).unwrap_or_default(),
                fixed: caps
                    .get(5)
                    .map(|m| m.as_str().trim().trim_end_matches('|').trim().to_string())
                    .unwrap_or_default(),
            });
        }
    }
    // De-dupe by CVE id while preserving order.
    let mut seen = std::collections::HashSet::new();
    out.retain(|f| seen.insert(f.id.clone()));
    out
}

fn extract_total_fixable(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?i)Total fixable HIGH/CRITICAL findings:\s*(\d+)")
        .expect("valid total regex");
    for line in text.lines() {
        let cleaned = clean_ci_line(line);
        if let Some(caps) = re.captures(&cleaned) {
            return caps.get(1).map(|m| m.as_str().to_string());
        }
    }
    None
}

fn format_job_failure_report(
    project: &str,
    pipeline_id: i64,
    pipeline_url: &str,
    pipeline_status: &str,
    job_id: i64,
    job_name: &str,
    analysis: &Value,
    raw_trace: &str,
) -> String {
    let mut out = String::new();
    out.push_str("## Why this pipeline failed\n\n");
    out.push_str(&format!("- **Project:** `{project}`\n"));
    out.push_str(&format!(
        "- **Pipeline:** `{pipeline_id}` ({pipeline_status})\n"
    ));
    out.push_str(&format!(
        "- **Failed job:** `{job_name}` (id `{job_id}`)\n"
    ));
    if !pipeline_url.is_empty() {
        // Keep URL bare (not in backticks) so the TUI can style it as a link.
        out.push_str(&format!("- **Pipeline URL:**\n  {pipeline_url}\n"));
    }
    out.push('\n');

    let root = analysis["first_meaningful_error"]
        .as_str()
        .map(clean_ci_line)
        .filter(|s| !s.is_empty());
    let root_text = root.clone().unwrap_or_default();
    let cves = extract_cve_findings(raw_trace);
    let total = extract_total_fixable(raw_trace);

    out.push_str("### Root cause\n\n");
    if let Some(root) = &root {
        out.push_str(&format!("{root}\n\n"));
    } else {
        out.push_str("Inconclusive from the job trace alone. Inspect the full job log or artifacts.\n\n");
    }

    if !cves.is_empty() {
        out.push_str("### Fixable vulnerabilities\n\n");
        if let Some(total) = total {
            out.push_str(&format!("Reported fixable HIGH/CRITICAL findings: **{total}**\n\n"));
        }
        out.push_str("| Severity | CVE | Package | Installed | Fixed in |\n");
        out.push_str("|---|---|---|---|---|\n");
        for cve in &cves {
            out.push_str(&format!(
                "| {} | `{}` | `{}` | `{}` | {} |\n",
                cve.severity, cve.id, cve.package, cve.installed, cve.fixed
            ));
        }
        out.push('\n');
        out.push_str("### What to do next\n\n");
        out.push_str(
            "1. Upgrade the reported packages (often Go `stdlib` via a newer Go toolchain).\n",
        );
        out.push_str("2. Rebuild the scanned image/binary.\n");
        out.push_str(
            "3. Ask harmony to retry this job/pipeline with your GitLab token (confirmed before the API call).\n",
        );
    } else if let Some(ctx) = analysis["context"].as_array() {
        let bullets: Vec<String> = ctx
            .iter()
            .filter_map(|v| v.as_str())
            .map(clean_ci_line)
            .filter(|s| !s.is_empty() && !is_generic_wrapper(s))
            // Keep the failing command / nearby lines; drop soft lint inventory noise.
            .filter(|s| !is_soft_lint_noise(s) || s.as_str() == root_text)
            .take(8)
            .map(|s| format!("- `{s}`"))
            .collect();
        if !bullets.is_empty() {
            out.push_str("### Nearby log evidence\n\n");
            out.push_str(&bullets.join("\n"));
            out.push_str("\n\n");
        }
        out.push_str("### What to do next\n\n");
        let root_lower = root_text.to_ascii_lowercase();
        if root_lower.contains("unexpected focused") || root_lower.contains("watch scope") {
            out.push_str(
                "1. Open the focused E2E scope helper that printed this message (often `hack/test-e2e-focused-snapshot-scope.sh`).\n",
            );
            out.push_str(
                "2. Align the operator watch namespaces with the namespaces the focused snapshot test expects.\n",
            );
            out.push_str(
                "3. Ask harmony to retry the failed job with your GitLab token (confirmed before the API call).\n",
            );
        } else {
            out.push_str("1. Inspect the root-cause line and the nearby command that produced it.\n");
            out.push_str(
                "2. Fix that failure, then ask harmony to retry the failed job (token + confirmation).\n",
            );
            if analysis["lint_warning_only"].as_bool() == Some(true) {
                out.push_str(
                    "3. Early golangci-lint/errcheck findings were warning-only (`GO_LINT_ENFORCE=false`) and did not fail this job.\n",
                );
            }
        }
    }

    out
}

fn is_soft_lint_noise(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("(errcheck)")
        || lower.contains("(staticcheck)")
        || lower.contains("golangci-lint")
        || lower.contains("go_lint_enforce=false")
        || lower.contains("warning-only")
        || lower.contains("error return value of")
        || lower.contains("is not checked")
        || lower.contains("is deprecated:")
        || lower.contains("sa1019:")
        || lower.contains("qf1008:")
}

fn is_generic_wrapper(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("job failed: exit status")
        || lower.contains("section_end:")
        || lower.contains("section_start:")
        || lower.contains("cleaning up project directory")
}

/// Public helper for unit tests / formatting without live GitLab calls.
pub fn format_trace_analysis_for_display(
    project: &str,
    pipeline_id: i64,
    pipeline_url: &str,
    pipeline_status: &str,
    job_id: i64,
    job_name: &str,
    raw_trace: &str,
) -> String {
    let analysis = analyze_failure_text(raw_trace, 6);
    format_job_failure_report(
        project,
        pipeline_id,
        pipeline_url,
        pipeline_status,
        job_id,
        job_name,
        &analysis,
        raw_trace,
    )
}

fn default_token_variable_names() -> Vec<String> {
    vec![
        "GITLAB_TOKEN".into(),
        "GL_TOKEN".into(),
        "GITLAB_PRIVATE_TOKEN".into(),
        "GH_PAT_ORAHUB".into(),
    ]
}

fn tokens_from_bashrc(names: &[String]) -> Vec<String> {
    let Some(home) = env::var_os("HOME") else {
        return vec![];
    };
    let Ok(content) = fs::read_to_string(std::path::PathBuf::from(home).join(".bashrc")) else {
        return vec![];
    };
    let mut tokens = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        for name in names {
            let prefix = format!("{name}=");
            let export_prefix = format!("export {name}=");
            if let Some(value) = line
                .strip_prefix(&prefix)
                .or_else(|| line.strip_prefix(&export_prefix))
            {
                let value = value.trim().trim_matches('\'').trim_matches('"');
                if !value.is_empty() && !tokens.iter().any(|token| token == value) {
                    tokens.push(value.to_string());
                }
            }
        }
    }
    tokens
}

fn token_from_bashrc(names: &[String]) -> Option<String> {
    tokens_from_bashrc(names).into_iter().next()
}

/// Resolve a GitLab token from the process environment first, then `~/.bashrc`.
/// Never returns or logs the token value to callers beyond use in API headers.
pub fn resolve_gitlab_token(names: &[String]) -> Option<String> {
    let mut candidates = names.to_vec();
    for extra in default_token_variable_names() {
        if !candidates.iter().any(|n| n == &extra) {
            candidates.push(extra);
        }
    }
    for name in &candidates {
        if let Ok(value) = env::var(name) {
            let value = value.trim().to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    token_from_bashrc(&candidates)
}

/// True when a token is available from env or bashrc (value never exposed).
pub fn gitlab_token_available(names: &[String]) -> bool {
    resolve_gitlab_token(names).is_some()
}

fn pipeline_id_from_url(url: &str) -> Option<i64> {
    let path = reqwest::Url::parse(url)
        .ok()?
        .path()
        .trim_matches('/')
        .to_string();
    let (_, pipeline) = path.split_once("/-/pipelines/")?;
    pipeline.split('/').next()?.parse().ok()
}

fn job_id_from_url(url: &str) -> Option<i64> {
    let path = reqwest::Url::parse(url)
        .ok()?
        .path()
        .trim_matches('/')
        .to_string();
    let (_, job) = path.split_once("/-/jobs/")?;
    job.split('/').next()?.parse().ok()
}

fn project_from_url(url: &str) -> Result<(String, String), ToolError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| ToolError::InvalidArgs(format!("invalid GitLab URL: {e}")))?;
    if parsed.scheme() != "https" {
        return Err(ToolError::InvalidArgs("GitLab URL must use HTTPS".into()));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ToolError::InvalidArgs("GitLab URL has no host".into()))?
        .to_string();
    let path = parsed.path().trim_matches('/');
    let before = path.split("/-/").next().unwrap_or("");
    if before.is_empty() {
        return Err(ToolError::InvalidArgs(
            "GitLab URL does not contain a project path".into(),
        ));
    }
    Ok((host, before.to_string()))
}

const ALLOWED_GITLAB_HOST: &str = "orahub.oci.oraclecorp.com";

fn host_not_allowed_result(host: &str) -> ToolResult {
    ToolResult {
        output: format!(
            "blocked: GitLab host `{host}` is not allowed. Use an https://{ALLOWED_GITLAB_HOST}/… project, pipeline, or job URL — or pass project_path + job_id/pipeline_id for that host."
        ),
        is_error: true,
    }
}

fn missing_credential_message() -> String {
    format!(
        "blocked: no GitLab token found in the environment ({}) or ~/.bashrc.\n\
         Next: export GITLAB_TOKEN / GL_TOKEN, or add `export GITLAB_TOKEN=…` to ~/.bashrc, then ask me to retry or re-investigate.\n\
         I will not ask you to click Retry in the browser unless you prefer that.",
        default_token_variable_names().join(", ")
    )
}

#[derive(Debug, Clone)]
struct GitlabTarget {
    host: String,
    project: String,
    pipeline_id: Option<i64>,
    job_id: Option<i64>,
}

fn resolve_gitlab_target(args: &Value) -> Result<GitlabTarget, ToolError> {
    let url = args["url"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let project_path = args["project_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let host_arg = args["host"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let pipeline_id = args["pipeline_id"].as_i64().or_else(|| {
        args["pipeline_id"]
            .as_str()
            .and_then(|s| s.trim().parse().ok())
    });
    let job_id = args["job_id"]
        .as_i64()
        .or_else(|| args["job_id"].as_str().and_then(|s| s.trim().parse().ok()));

    if let Some(url) = url {
        let (host, project) = project_from_url(url)?;
        return Ok(GitlabTarget {
            host,
            project,
            pipeline_id: pipeline_id.or_else(|| pipeline_id_from_url(url)),
            job_id: job_id.or_else(|| job_id_from_url(url)),
        });
    }

    let Some(project) = project_path.map(str::to_string) else {
        return Err(ToolError::InvalidArgs(
            "Provide an HTTPS GitLab URL, or project_path plus pipeline_id or job_id. Example: {\"project_path\":\"group/proj\",\"job_id\":123} or a …/-/pipelines/<id> / …/-/jobs/<id> URL.".into(),
        ));
    };
    if pipeline_id.is_none() && job_id.is_none() {
        return Err(ToolError::InvalidArgs(
            "project_path requires pipeline_id or job_id when no URL is given.".into(),
        ));
    }
    Ok(GitlabTarget {
        host: host_arg.unwrap_or(ALLOWED_GITLAB_HOST).to_string(),
        project,
        pipeline_id,
        job_id,
    })
}

fn token_names_from_args(args: &Value) -> Vec<String> {
    args["token_variables"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_else(default_token_variable_names)
}

pub struct CredentialStatusTool;
#[async_trait]
impl Tool for CredentialStatusTool {
    fn name(&self) -> &str {
        "credential_status"
    }
    fn description(&self) -> &str {
        "Check whether an allowed GitLab credential exists in the environment or ~/.bashrc without reading or revealing its value."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object","properties":{"variable_names":{"type":"array","items":{"type":"string"}}},"required":["variable_names"]})
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        let names = args["variable_names"]
            .as_array()
            .ok_or_else(|| ToolError::InvalidArgs("variable_names required".into()))?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>();
        let found = gitlab_token_available(&names);
        Ok(ToolResult {
            output: format!("credential_available: {found}"),
            is_error: !found,
        })
    }
}

pub struct GitlabInvestigateTool;
#[async_trait]
impl Tool for GitlabInvestigateTool {
    fn name(&self) -> &str {
        "gitlab_investigate_failed_jobs"
    }
    fn description(&self) -> &str {
        "Safely investigate failed GitLab CI jobs. Accepts a pipeline/job/project HTTPS URL, or project_path plus pipeline_id or job_id. Uses GITLAB_TOKEN / GL_TOKEN / bashrc credentials internally and never reveals them."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "url":{"type":"string","description":"HTTPS GitLab project, pipeline, or job URL"},
                "project_path":{"type":"string","description":"group/project path when no URL is given"},
                "host":{"type":"string","description":"GitLab host; defaults to the allowed Orahub host"},
                "pipeline_id":{"type":"integer"},
                "job_id":{"type":"integer"},
                "token_variables":{"type":"array","items":{"type":"string"}}
            }
        })
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        let target = match resolve_gitlab_target(&args) {
            Ok(t) => t,
            Err(ToolError::InvalidArgs(msg)) => {
                return Ok(ToolResult {
                    output: format!(
                        "blocked: {msg}\n\
                         Next: paste an https://{ALLOWED_GITLAB_HOST}/…/-/pipelines/<id> or …/-/jobs/<id> URL, or pass project_path + job_id/pipeline_id."
                    ),
                    is_error: true,
                });
            }
            Err(e) => return Err(e),
        };
        if target.host != ALLOWED_GITLAB_HOST {
            return Ok(host_not_allowed_result(&target.host));
        }
        let names = token_names_from_args(&args);
        let Some(token) = resolve_gitlab_token(&names) else {
            return Ok(ToolResult {
                output: missing_credential_message(),
                is_error: true,
            });
        };
        let host = target.host;
        let project = target.project;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let encoded = urlencoding::encode(&project);

        // Direct job investigation when a job id is known.
        if let Some(jid) = target.job_id {
            return investigate_single_job(&client, &host, &project, &encoded, &token, jid).await;
        }

        let requested_pipeline = target.pipeline_id;
        let endpoint = match requested_pipeline {
            Some(id) => format!("https://{host}/api/v4/projects/{encoded}/pipelines/{id}"),
            None => format!("https://{host}/api/v4/projects/{encoded}/pipelines?source=schedule&status=failed&per_page=5"),
        };
        let response = client
            .get(endpoint)
            .header("PRIVATE-TOKEN", token.clone())
            .send()
            .await
            .map_err(|e| ToolError::Execution(format!("GitLab request failed: {e}")))?;
        if !response.status().is_success() {
            return Ok(ToolResult {
                output: format!("blocked: GitLab API returned {}", response.status()),
                is_error: true,
            });
        }
        let payload: Value = response
            .json()
            .await
            .map_err(|e| ToolError::Execution(format!("invalid GitLab response: {e}")))?;
        let pipelines: Vec<Value> = if requested_pipeline.is_some() {
            vec![payload]
        } else {
            serde_json::from_value(payload)
                .map_err(|e| ToolError::Execution(format!("invalid GitLab pipeline list: {e}")))?
        };
        let mut sections = Vec::new();
        if requested_pipeline.is_none() {
            sections.push(format!(
                "## Failed scheduled pipelines\n\nFound **{}** recent failed scheduled pipeline(s) for `{project}`.\n",
                pipelines.len()
            ));
        }
        for pipeline in pipelines.into_iter().take(5) {
            let id = pipeline["id"].as_i64().unwrap_or_default();
            let web = pipeline["web_url"].as_str().unwrap_or("");
            let status = pipeline["status"].as_str().unwrap_or("unknown");
            if status != "failed" && requested_pipeline.is_some() {
                sections.push(format!(
                    "## Pipeline status\n\nPipeline `{id}` is **{status}**, not failed.\n\nURL: {web}\n"
                ));
                continue;
            }
            let jobs_url = format!(
                "https://{host}/api/v4/projects/{encoded}/pipelines/{id}/jobs?scope[]=failed&per_page=20"
            );
            let jobs_resp = client
                .get(jobs_url)
                .header("PRIVATE-TOKEN", token.clone())
                .send()
                .await
                .map_err(|e| ToolError::Execution(format!("GitLab jobs request failed: {e}")))?;
            if !jobs_resp.status().is_success() {
                sections.push(format!(
                    "## Pipeline `{id}`\n\nCould not list failed jobs (API {}).\n",
                    jobs_resp.status()
                ));
                continue;
            }
            let jobs: Vec<Value> = jobs_resp
                .json()
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if jobs.is_empty() {
                sections.push(format!(
                    "## Pipeline `{id}`\n\nStatus: **{status}**\nURL: {web}\n\nNo failed jobs were returned by the API.\n"
                ));
                continue;
            }
            for job in jobs.into_iter().take(10) {
                let jid = job["id"].as_i64().unwrap_or_default();
                let name = job["name"].as_str().unwrap_or("unknown");
                let trace_url =
                    format!("https://{host}/api/v4/projects/{encoded}/jobs/{jid}/trace");
                let trace = client
                    .get(trace_url)
                    .header("PRIVATE-TOKEN", token.clone())
                    .send()
                    .await;
                match trace {
                    Ok(r) if r.status().is_success() => {
                        let mut body = r.text().await.unwrap_or_default();
                        if body.len() > MAX_TRACE {
                            body = body[body.len() - MAX_TRACE..].to_string()
                        }
                        let analysis = analyze_failure_text(&body, 6);
                        sections.push(format_job_failure_report(
                            &project, id, web, status, jid, name, &analysis, &body,
                        ));
                    }
                    Ok(r) => sections.push(format!(
                        "## Why this pipeline failed\n\n- **Failed job:** `{name}` (`{jid}`)\n- **Trace unavailable:** API {}\n",
                        r.status()
                    )),
                    Err(_) => sections.push(format!(
                        "## Why this pipeline failed\n\n- **Failed job:** `{name}` (`{jid}`)\n- **Trace unavailable:** request failed\n"
                    )),
                }
            }
        }
        Ok(ToolResult {
            output: sections.join("\n"),
            is_error: false,
        })
    }
}

async fn investigate_single_job(
    client: &reqwest::Client,
    host: &str,
    project: &str,
    encoded: &str,
    token: &str,
    job_id: i64,
) -> Result<ToolResult, ToolError> {
    let job_url = format!("https://{host}/api/v4/projects/{encoded}/jobs/{job_id}");
    let job_resp = client
        .get(&job_url)
        .header("PRIVATE-TOKEN", token)
        .send()
        .await
        .map_err(|e| ToolError::Execution(format!("GitLab job request failed: {e}")))?;
    if !job_resp.status().is_success() {
        return Ok(ToolResult {
            output: format!(
                "blocked: GitLab job `{job_id}` lookup returned {}.\n\
                 Next: verify project_path/job_id, or paste the job URL, then retry.",
                job_resp.status()
            ),
            is_error: true,
        });
    }
    let job: Value = job_resp
        .json()
        .await
        .map_err(|e| ToolError::Execution(e.to_string()))?;
    let name = job["name"].as_str().unwrap_or("unknown");
    let status = job["status"].as_str().unwrap_or("unknown");
    let pipeline_id = job["pipeline"]["id"].as_i64().unwrap_or_default();
    let web = job["pipeline"]["web_url"]
        .as_str()
        .or_else(|| job["web_url"].as_str())
        .unwrap_or("");
    let trace_url = format!("https://{host}/api/v4/projects/{encoded}/jobs/{job_id}/trace");
    let trace = client
        .get(trace_url)
        .header("PRIVATE-TOKEN", token)
        .send()
        .await;
    match trace {
        Ok(r) if r.status().is_success() => {
            let mut body = r.text().await.unwrap_or_default();
            if body.len() > MAX_TRACE {
                body = body[body.len() - MAX_TRACE..].to_string();
            }
            let analysis = analyze_failure_text(&body, 6);
            Ok(ToolResult {
                output: format_job_failure_report(
                    project, pipeline_id, web, status, job_id, name, &analysis, &body,
                ),
                is_error: false,
            })
        }
        Ok(r) => Ok(ToolResult {
            output: format!(
                "## Why this job failed\n\n- **Failed job:** `{name}` (`{job_id}`)\n- **Status:** {status}\n- **Trace unavailable:** API {}\n\
                 Next: check token scopes, or open the job URL in GitLab.",
                r.status()
            ),
            is_error: true,
        }),
        Err(e) => Ok(ToolResult {
            output: format!(
                "## Why this job failed\n\n- **Failed job:** `{name}` (`{job_id}`)\n- **Trace unavailable:** {e}\n"
            ),
            is_error: true,
        }),
    }
}

pub struct GitlabRetryJobTool;
#[async_trait]
impl Tool for GitlabRetryJobTool {
    fn name(&self) -> &str {
        "gitlab_retry_job"
    }
    fn description(&self) -> &str {
        "Retry a GitLab CI job via the API using env/bashrc credentials. Requires user confirmation in the TUI. Accepts a job URL or project_path + job_id."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "url":{"type":"string"},
                "project_path":{"type":"string"},
                "host":{"type":"string"},
                "job_id":{"type":"integer"},
                "token_variables":{"type":"array","items":{"type":"string"}}
            }
        })
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        let target = match resolve_gitlab_target(&args) {
            Ok(t) => t,
            Err(ToolError::InvalidArgs(msg)) => {
                return Ok(ToolResult {
                    output: format!("blocked: {msg}"),
                    is_error: true,
                });
            }
            Err(e) => return Err(e),
        };
        let Some(job_id) = target.job_id else {
            return Ok(ToolResult {
                output: format!(
                    "blocked: gitlab_retry_job needs a job URL (…/-/jobs/<id>) or project_path + job_id.\n\
                     Next: pass the failed job id from the investigation report, or use gitlab_retry_pipeline."
                ),
                is_error: true,
            });
        };
        if target.host != ALLOWED_GITLAB_HOST {
            return Ok(host_not_allowed_result(&target.host));
        }
        let names = token_names_from_args(&args);
        let Some(token) = resolve_gitlab_token(&names) else {
            return Ok(ToolResult {
                output: missing_credential_message(),
                is_error: true,
            });
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let encoded = urlencoding::encode(&target.project);
        let endpoint = format!(
            "https://{}/api/v4/projects/{encoded}/jobs/{job_id}/retry",
            target.host
        );
        let response = client
            .post(endpoint)
            .header("PRIVATE-TOKEN", token)
            .send()
            .await
            .map_err(|e| ToolError::Execution(format!("GitLab retry failed: {e}")))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Ok(ToolResult {
                output: format!(
                    "blocked: GitLab job retry returned {status}.\n\
                     Next: confirm the token can retry jobs, or retry the whole pipeline with gitlab_retry_pipeline."
                ),
                is_error: true,
            });
        }
        let new_id = body["id"].as_i64().unwrap_or(job_id);
        let name = body["name"].as_str().unwrap_or("job");
        let web = body["web_url"].as_str().unwrap_or("");
        Ok(ToolResult {
            output: format!(
                "Retried GitLab job `{name}` (was `{job_id}`, new id `{new_id}`) in `{}`.\n{web}",
                target.project
            ),
            is_error: false,
        })
    }
}

pub struct GitlabRetryPipelineTool;
#[async_trait]
impl Tool for GitlabRetryPipelineTool {
    fn name(&self) -> &str {
        "gitlab_retry_pipeline"
    }
    fn description(&self) -> &str {
        "Retry a GitLab CI pipeline via the API using env/bashrc credentials. Requires user confirmation in the TUI. Accepts a pipeline URL or project_path + pipeline_id."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "url":{"type":"string"},
                "project_path":{"type":"string"},
                "host":{"type":"string"},
                "pipeline_id":{"type":"integer"},
                "token_variables":{"type":"array","items":{"type":"string"}}
            }
        })
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        let target = match resolve_gitlab_target(&args) {
            Ok(t) => t,
            Err(ToolError::InvalidArgs(msg)) => {
                return Ok(ToolResult {
                    output: format!("blocked: {msg}"),
                    is_error: true,
                });
            }
            Err(e) => return Err(e),
        };
        let Some(pipeline_id) = target.pipeline_id else {
            return Ok(ToolResult {
                output: format!(
                    "blocked: gitlab_retry_pipeline needs a pipeline URL (…/-/pipelines/<id>) or project_path + pipeline_id.\n\
                     Next: paste the pipeline URL from the investigation report, or retry a specific job with gitlab_retry_job."
                ),
                is_error: true,
            });
        };
        if target.host != ALLOWED_GITLAB_HOST {
            return Ok(host_not_allowed_result(&target.host));
        }
        let names = token_names_from_args(&args);
        let Some(token) = resolve_gitlab_token(&names) else {
            return Ok(ToolResult {
                output: missing_credential_message(),
                is_error: true,
            });
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let encoded = urlencoding::encode(&target.project);
        let endpoint = format!(
            "https://{}/api/v4/projects/{encoded}/pipelines/{pipeline_id}/retry",
            target.host
        );
        let response = client
            .post(endpoint)
            .header("PRIVATE-TOKEN", token)
            .send()
            .await
            .map_err(|e| ToolError::Execution(format!("GitLab pipeline retry failed: {e}")))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Ok(ToolResult {
                output: format!(
                    "blocked: GitLab pipeline retry returned {status}.\n\
                     Next: confirm token permissions, or retry a single failed job with gitlab_retry_job."
                ),
                is_error: true,
            });
        }
        let new_id = body["id"].as_i64().unwrap_or(pipeline_id);
        let web = body["web_url"].as_str().unwrap_or("");
        Ok(ToolResult {
            output: format!(
                "Retried GitLab pipeline `{pipeline_id}` → new pipeline `{new_id}` in `{}`.\n{web}",
                target.project
            ),
            is_error: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_trivy_failure_readably() {
        let trace = r#"
2026-12-27T05:18:17.062044Z 01O HIGH CVE-2026-97048 package=stdlib installed=v1.27.4 fixed=1.26.12, 1.27.5
2026-12-27T05:18:17.062045Z 01O HIGH CVE-2026-97049 package=stdlib installed=v1.27.4 fixed=1.26.12, 1.27.5
2026-12-27T05:18:17.062046Z 01O HIGH CVE-2026-97050 package=stdlib installed=v1.27.4 fixed=1.27.5
2026-12-27T05:18:17.087275Z 01O Total fixable HIGH/CRITICAL findings: 12
2026-12-27T05:18:17.087348Z 01E Trivy policy gate failed: remediate the reported fixable vulnerabilities.
2026-12-27T05:18:17.551526Z 00O ERROR: Job failed: exit status 1
"#;
        let report = format_trace_analysis_for_display(
            "rac-docker-dev/oracle-database-operator",
            19467566,
            "https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/pipelines/19467566",
            "failed",
            65622593,
            "trivy-policy-gate",
            trace,
        );
        assert!(report.contains("## Why this pipeline failed"));
        assert!(report.contains("trivy-policy-gate"));
        assert!(report.contains("Trivy policy gate failed"));
        assert!(report.contains("| Severity | CVE |"));
        assert!(report.contains("CVE-2026-97048"));
        assert!(report.contains("Total fixable HIGH/CRITICAL findings: **12**") || report.contains("**12**"));
        assert!(!report.contains("01E"));
        assert!(!report.contains("root_cause_context"));
        assert!(!report.contains(" | 2026-12-27"));
    }

    #[test]
    fn formats_focused_watch_scope_failure_not_errcheck() {
        let trace = r#"
2026-12-27T01:42:23.003132Z 01O scripts/fortify_go_shadow_translate.go:105:21: Error return value of `mapFile.Close` is not checked (errcheck)
2026-12-27T01:42:23.019407Z 01O WARNING: golangci-lint reported issues, but this diagnostic run is warning-only because GO_LINT_ENFORCE=false.
2026-12-27T01:42:56.540253Z 01O $ bash hack/test-e2e-focused-snapshot-scope.sh
2026-12-27T01:42:56.615270Z 01E unexpected focused operator watch scope: cman-ns,oracle-database-operator-system,orestart-e2e
2026-12-27T01:42:57.320117Z 00O ERROR: Job failed: exit status 1
"#;
        let report = format_trace_analysis_for_display(
            "rac-docker-dev/oracle-database-operator",
            19467132,
            "https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/pipelines/19467132",
            "failed",
            65615326,
            "build-operator",
            trace,
        );
        assert!(report.contains("## Why this pipeline failed"));
        assert!(report.contains("build-operator"));
        assert!(report.contains("unexpected focused operator watch scope"));
        assert!(report.contains("test-e2e-focused-snapshot-scope.sh"));
        assert!(report.contains("### Nearby log evidence"));
        assert!(report.contains("### What to do next"));
        assert!(!report.to_ascii_lowercase().contains("errcheck"));
        assert!(!report.contains("01E"));
        assert!(report.contains("ask harmony to retry") || report.contains("retry the failed job"));
    }

    #[test]
    fn parses_job_and_pipeline_ids_from_urls() {
        let pipe = "https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/pipelines/19467132";
        let job = "https://orahub.oci.oraclecorp.com/rac-docker-dev/oracle-database-operator/-/jobs/65615326";
        assert_eq!(pipeline_id_from_url(pipe), Some(19467132));
        assert_eq!(job_id_from_url(job), Some(65615326));
        let (host, project) = project_from_url(job).unwrap();
        assert_eq!(host, ALLOWED_GITLAB_HOST);
        assert_eq!(project, "rac-docker-dev/oracle-database-operator");
    }

    #[test]
    fn resolve_target_accepts_project_path_and_job_id() {
        let args = json!({
            "project_path": "rac-docker-dev/oracle-database-operator",
            "job_id": 65615326
        });
        let target = resolve_gitlab_target(&args).unwrap();
        assert_eq!(target.project, "rac-docker-dev/oracle-database-operator");
        assert_eq!(target.job_id, Some(65615326));
        assert_eq!(target.host, ALLOWED_GITLAB_HOST);
    }

    #[test]
    fn resolve_target_rejects_empty_args_with_actionable_error() {
        let err = resolve_gitlab_target(&json!({})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("project_path") || msg.contains("URL"));
    }

    #[test]
    fn resolve_token_prefers_environment() {
        // SAFETY: test-only env mutation for credential resolution.
        env::set_var("GITLAB_TOKEN", "test-token-value-not-real");
        let token = resolve_gitlab_token(&[]);
        env::remove_var("GITLAB_TOKEN");
        assert_eq!(token.as_deref(), Some("test-token-value-not-real"));
    }
}

fn merge_request_iid_from_url(url: &str) -> Option<i64> {
    let path = reqwest::Url::parse(url)
        .ok()?
        .path()
        .trim_matches('/')
        .to_string();
    let (_, iid) = path.split_once("/-/merge_requests/")?;
    iid.split('/').next()?.parse().ok()
}

pub struct GitlabMergeRequestStatusTool;
#[async_trait]
impl Tool for GitlabMergeRequestStatusTool {
    fn name(&self) -> &str {
        "gitlab_merge_request_status"
    }
    fn description(&self) -> &str {
        "Safely report the exact status of an Orahub GitLab merge request. Uses configured credentials internally and returns a concise summary."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"]})
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        let url = args["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("url required".into()))?;
        let (host, project) = project_from_url(url)?;
        let Some(iid) = merge_request_iid_from_url(url) else {
            return Err(ToolError::InvalidArgs(
                "GitLab merge request URL required".into(),
            ));
        };
        if host != "orahub.oci.oraclecorp.com" {
            return Ok(ToolResult {
                output: "blocked: GitLab host is not allowed by this workflow".into(),
                is_error: true,
            });
        }
        let names = default_token_variable_names();
        let Some(token) = resolve_gitlab_token(&names) else {
            return Ok(ToolResult {
                output: missing_credential_message(),
                is_error: true,
            });
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let encoded = urlencoding::encode(&project);
        let candidate = client
            .get(format!(
                "https://{host}/api/v4/projects/{encoded}/merge_requests/{iid}"
            ))
            .header("PRIVATE-TOKEN", token)
            .send()
            .await
            .map_err(|e| ToolError::Execution(format!("GitLab request failed: {e}")))?;
        if !candidate.status().is_success() {
            return Ok(ToolResult {
                output: format!(
                    "blocked: GitLab credentials were rejected ({}).\n\
                     Next: check GITLAB_TOKEN / GL_TOKEN in the environment or ~/.bashrc, then retry.",
                    candidate.status()
                ),
                is_error: true,
            });
        }
        let mr = candidate;
        let mr: Value = mr
            .json()
            .await
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let pipeline = mr.get("head_pipeline").cloned().unwrap_or(Value::Null);
        let lines = vec![
            format!("MR !{iid}: {}", mr["title"].as_str().unwrap_or("untitled")),
            format!("state: {}", mr["state"].as_str().unwrap_or("unknown")),
            format!(
                "merge_status: {}",
                mr["detailed_merge_status"]
                    .as_str()
                    .or_else(|| mr["merge_status"].as_str())
                    .unwrap_or("unknown")
            ),
            format!(
                "conflicts: {}",
                mr["has_conflicts"].as_bool().unwrap_or(false)
            ),
            format!(
                "source -> target: {} -> {}",
                mr["source_branch"].as_str().unwrap_or(""),
                mr["target_branch"].as_str().unwrap_or("")
            ),
            format!(
                "head_pipeline: {} ({})",
                pipeline["id"]
                    .as_i64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "none".into()),
                pipeline["status"].as_str().unwrap_or("none")
            ),
            format!("url: {}", mr["web_url"].as_str().unwrap_or(url)),
        ];
        Ok(ToolResult {
            output: lines.join("\n"),
            is_error: false,
        })
    }
}
