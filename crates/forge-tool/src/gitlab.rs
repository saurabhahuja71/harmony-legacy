use crate::{analyze::analyze_failure_text, Tool, ToolError, ToolResult};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{env, fs};

// Keep enough complete trace to find the first actionable error, but never render it raw.
const MAX_TRACE: usize = 1_048_576;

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
fn pipeline_id_from_url(url: &str) -> Option<i64> {
    let path = reqwest::Url::parse(url)
        .ok()?
        .path()
        .trim_matches('/')
        .to_string();
    let (_, pipeline) = path.split_once("/-/pipelines/")?;
    pipeline.split('/').next()?.parse().ok()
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

pub struct CredentialStatusTool;
#[async_trait]
impl Tool for CredentialStatusTool {
    fn name(&self) -> &str {
        "credential_status"
    }
    fn description(&self) -> &str {
        "Check whether an allowed credential name exists in ~/.bashrc without reading or revealing its value."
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
        let found = token_from_bashrc(&names).is_some();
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
        "Safely investigate recent failed scheduled GitLab pipeline jobs from a GitLab project or schedule URL. It uses configured GitLab token names internally and never reveals credentials."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object","properties":{"url":{"type":"string"},"token_variables":{"type":"array","items":{"type":"string"}}},"required":["url"]})
    }
    async fn execute(&self, args: Value) -> Result<ToolResult, ToolError> {
        let url = args["url"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidArgs("url required".into()))?;
        let (host, project) = project_from_url(url)?;
        if host != "orahub.oci.oraclecorp.com" {
            return Ok(ToolResult {
                output: "blocked: GitLab host is not allowed by this workflow".into(),
                is_error: true,
            });
        }
        let names = args["token_variables"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_else(|| vec!["GITLAB_TOKEN".into(), "GITLAB_PRIVATE_TOKEN".into()]);
        let Some(token) = token_from_bashrc(&names) else {
            return Ok(ToolResult {
                output: "blocked: no configured GitLab credential variable was found".into(),
                is_error: true,
            });
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let encoded = urlencoding::encode(&project);
        let requested_pipeline = pipeline_id_from_url(url);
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
        let mut lines = vec![format!("project: {project}")];
        if let Some(id) = requested_pipeline {
            let status = pipelines
                .first()
                .and_then(|pipeline| pipeline["status"].as_str())
                .unwrap_or("unknown");
            lines.push(format!("requested_pipeline: {id} status: {status}"));
            if status != "failed" {
                lines.push("result: requested pipeline is not failed".into());
            }
        } else {
            lines.push(format!("failed_scheduled_pipelines: {}", pipelines.len()));
        }
        for pipeline in pipelines.into_iter().take(5) {
            let id = pipeline["id"].as_i64().unwrap_or_default();
            let web = pipeline["web_url"].as_str().unwrap_or("");
            lines.push(format!("pipeline: {id} {web}"));
            let jobs_url=format!("https://{host}/api/v4/projects/{encoded}/pipelines/{id}/jobs?scope[]=failed&per_page=20");
            let jobs_resp = client
                .get(jobs_url)
                .header("PRIVATE-TOKEN", token.clone())
                .send()
                .await
                .map_err(|e| ToolError::Execution(format!("GitLab jobs request failed: {e}")))?;
            if !jobs_resp.status().is_success() {
                lines.push(format!("jobs_blocked: {}", jobs_resp.status()));
                continue;
            }
            let jobs: Vec<Value> = jobs_resp
                .json()
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            for job in jobs.into_iter().take(10) {
                let jid = job["id"].as_i64().unwrap_or_default();
                let name = job["name"].as_str().unwrap_or("unknown");
                lines.push(format!("failed_job: {jid} {name}"));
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
                        let analysis = analyze_failure_text(&body, 5);
                        match analysis["status"].as_str().unwrap_or("inconclusive") {
                            "root_cause_candidate" => {
                                let root = analysis["first_meaningful_error"]
                                    .as_str()
                                    .unwrap_or("unknown");
                                let context = analysis["context"]
                                    .as_array()
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(|item| item.as_str())
                                            .collect::<Vec<_>>()
                                            .join(" | ")
                                    })
                                    .unwrap_or_default();
                                lines.push(format!("root_cause {jid}: {root}"));
                                lines.push(format!("root_cause_context {jid}: {context}"));
                            }
                            _ => lines.push(format!(
                                "root_cause {jid}: inconclusive; {}",
                                analysis["missing_evidence"]
                                    .as_str()
                                    .unwrap_or("inspect the complete job trace or artifacts")
                            )),
                        }
                    }
                    Ok(r) => lines.push(format!("trace_blocked {jid}: {}", r.status())),
                    Err(_) => lines.push(format!("trace_blocked {jid}: request failed")),
                }
            }
        }
        Ok(ToolResult {
            output: lines.join("\n"),
            is_error: false,
        })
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
        let tokens = tokens_from_bashrc(&[
            "GITLAB_TOKEN".into(),
            "GITLAB_PRIVATE_TOKEN".into(),
            "GH_PAT_ORAHUB".into(),
        ]);
        if tokens.is_empty() {
            return Ok(ToolResult {
                output: "blocked: no configured GitLab credential variable was found".into(),
                is_error: true,
            });
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ToolError::Execution(e.to_string()))?;
        let encoded = urlencoding::encode(&project);
        let mut response = None;
        for token in tokens {
            let candidate = client
                .get(format!(
                    "https://{host}/api/v4/projects/{encoded}/merge_requests/{iid}"
                ))
                .header("PRIVATE-TOKEN", token)
                .send()
                .await
                .map_err(|e| ToolError::Execution(format!("GitLab request failed: {e}")))?;
            if candidate.status().is_success() {
                response = Some(candidate);
                break;
            }
        }
        let Some(mr) = response else {
            return Ok(ToolResult {
                output: "blocked: configured GitLab credentials were rejected".into(),
                is_error: true,
            });
        };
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
