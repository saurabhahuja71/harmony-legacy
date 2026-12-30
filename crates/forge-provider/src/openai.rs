use crate::{
    BoxStream, ChatRequest, ChatResponse, LlmProvider, Message, ProviderError, StreamEvent,
    TokenUsage, ToolCall,
};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Clone)]
pub struct OpenAiCompatibleProvider {
    name: String,
    base_url: String,
    api_key: Option<String>,
    models: Vec<String>,
    headers: BTreeMap<String, String>,
    client: Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
        models: Vec<String>,
        headers: BTreeMap<String, String>,
    ) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(300))
            .pool_max_idle_per_host(0)
            .build()
            .expect("http client");
        Self {
            name: name.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            models,
            headers,
            client,
        }
    }

    fn endpoint_url(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        }
    }
}

#[derive(Serialize)]
struct ApiChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tools: &'a [crate::ToolDefinition],
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Legacy OpenAI/compatible limit (Grok, Llama, many local servers).
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    /// Required by GPT-5.x / o-series on OCI Generative AI and OpenAI.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    /// GPT-5.x Chat Completions + tools require reasoning_effort=none.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    stream: bool,
}

/// GPT-5.x and o-series reject `max_tokens` and require `max_completion_tokens`.
fn uses_max_completion_tokens(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("gpt-5")
        || m.contains("gpt-4.1")
        || m.contains("o1")
        || m.contains("o3")
        || m.contains("o4-mini")
        || m.contains("codex")
}

fn build_api_request<'a>(request: &'a ChatRequest, stream: bool) -> ApiChatRequest<'a> {
    let use_completion = uses_max_completion_tokens(&request.model);
    let has_tools = !request.tools.is_empty();
    ApiChatRequest {
        model: &request.model,
        messages: &request.messages,
        tools: &request.tools,
        // Some GPT-5 endpoints only accept the default temperature.
        temperature: if use_completion {
            None
        } else {
            Some(request.temperature)
        },
        max_tokens: if use_completion {
            None
        } else {
            Some(request.max_tokens)
        },
        max_completion_tokens: if use_completion {
            Some(request.max_tokens)
        } else {
            None
        },
        // Without this, OCI GPT-5.x returns 400 when tools are present.
        reasoning_effort: if use_completion && has_tools {
            Some("none")
        } else {
            None
        },
        stream,
    }
}

#[derive(Deserialize)]
struct ApiChatResponse {
    choices: Vec<ApiChoice>,
    usage: Option<ApiUsage>,
}

#[derive(Deserialize)]
struct ApiChoice {
    message: ApiMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ApiMessage {
    role: String,
    content: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Deserialize)]
struct ApiUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<ApiUsage>,
}

#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct StreamDelta {
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<StreamToolCallDelta>>,
}

#[derive(Deserialize)]
struct StreamToolCallDelta {
    #[serde(default)]
    index: usize,
    id: Option<String>,
    function: Option<StreamFunctionDelta>,
}

#[derive(Deserialize)]
struct StreamFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[async_trait]
impl LlmProvider for OpenAiCompatibleProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn supports_model(&self, model: &str) -> bool {
        self.models.is_empty() || self.models.iter().any(|m| m == model)
    }

    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse, ProviderError> {
        let url = self.endpoint_url();
        let body = build_api_request(&request, false);

        let mut req = self.client.post(&url).json(&body);
        for (name, value) in &self.headers {
            req = req.header(name, value);
        }
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(api_error_from_response(resp).await);
        }

        let parsed: ApiChatResponse = resp
            .json()
            .await
            .map_err(|e| ProviderError::Parse(e.to_string()))?;

        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| ProviderError::Api("no choices".into()))?;

        let message = match choice.message.role.as_str() {
            "assistant" => Message::Assistant {
                content: choice.message.content,
                tool_calls: choice.message.tool_calls,
            },
            "system" => Message::System {
                content: choice.message.content.unwrap_or_default(),
            },
            _ => Message::Assistant {
                content: choice.message.content,
                tool_calls: choice.message.tool_calls,
            },
        };

        Ok(ChatResponse {
            message,
            finish_reason: choice.finish_reason,
            usage: parsed
                .usage
                .map(|u| TokenUsage {
                    prompt_tokens: u.prompt_tokens,
                    completion_tokens: u.completion_tokens,
                    total_tokens: u.total_tokens,
                })
                .unwrap_or_default(),
        })
    }

    async fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> Result<BoxStream<StreamEvent>, ProviderError> {
        let url = self.endpoint_url();
        let body = build_api_request(&request, true);
        tracing::debug!(model = %request.model, tool_count = request.tools.len(), message_count = request.messages.len(), "sending streaming chat request");

        let mut req = self.client.post(&url).json(&body);
        for (name, value) in &self.headers {
            req = req.header(name, value);
        }
        if let Some(key) = &self.api_key {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        let status = resp.status();
        tracing::debug!(
            %status,
            content_type = ?resp.headers().get("content-type"),
            "stream response received"
        );
        if !status.is_success() {
            return Err(api_error_from_response(resp).await);
        }

        // Buffer the full SSE body before yielding events.
        // True line-by-line streaming is nicer in the TUI, but several local
        // OpenAI-compatible stacks (SGLang, some Ollama reverse proxies) hang
        // the HTTP body / connection pool after the last content delta unless
        // the response is fully drained. This keeps turns reliable.
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ProviderError::Http(e.to_string()))?;
        let text = String::from_utf8_lossy(&bytes);
        tracing::debug!(len = text.len(), "stream body read");

        let mut events = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            if data == "[DONE]" {
                events.push(StreamEvent::Done(ChatResponse {
                    message: Message::Assistant {
                        content: None,
                        tool_calls: None,
                    },
                    finish_reason: Some("stop".into()),
                    usage: TokenUsage::default(),
                }));
                continue;
            }
            match serde_json::from_str::<StreamChunk>(data) {
                Ok(chunk) => {
                    let parsed = parse_stream_chunk(chunk);
                    tracing::debug!(
                        event_count = parsed.len(),
                        "parsed streaming response chunk"
                    );
                    events.extend(parsed);
                }
                Err(e) => events.push(StreamEvent::Error(format!("parse error: {e}"))),
            }
        }

        Ok(Box::pin(futures::stream::iter(events)))
    }
}

async fn api_error_from_response(resp: reqwest::Response) -> ProviderError {
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let text = resp.text().await.unwrap_or_default();
    ProviderError::Api(format_api_error(status.as_u16(), retry_after, &text))
}

/// Compact provider failure string for retries and the TUI. Avoid dumping full JSON.
pub(crate) fn format_api_error(status: u16, retry_after: Option<u64>, body: &str) -> String {
    let mut msg = extract_api_error_message(body)
        .map(|m| format!("{status}: {m}"))
        .unwrap_or_else(|| {
            let brief = body.lines().next().unwrap_or(body).trim();
            if brief.is_empty() {
                format!("{status}")
            } else if brief.len() > 180 {
                format!("{status}: {}…", &brief[..180])
            } else {
                format!("{status}: {brief}")
            }
        });
    if status == 429 || msg.to_ascii_lowercase().contains("resource-exhausted") {
        if let Some(secs) = retry_after {
            msg = format!("{msg} retry_after={secs}");
        } else {
            msg = format!("{msg} retry_after=30");
        }
    } else if let Some(secs) = retry_after {
        msg = format!("{msg} retry_after={secs}");
    }
    msg
}

fn extract_api_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let message = value
        .pointer("/error/message")
        .or_else(|| value.pointer("/message"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let code = value
        .pointer("/error/code")
        .or_else(|| value.pointer("/code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if code.is_empty() {
        Some(message.to_string())
    } else {
        Some(format!("{message} ({code})"))
    }
}

/// One SSE `data:` JSON object can carry content, tool-call deltas, *and*
/// `finish_reason` together (common with SGLang). Emit every signal so the
/// agent loop always sees a terminal Done event.
fn parse_stream_chunk(chunk: StreamChunk) -> Vec<StreamEvent> {
    let usage = chunk.usage.map(|u| TokenUsage {
        prompt_tokens: u.prompt_tokens,
        completion_tokens: u.completion_tokens,
        total_tokens: u.total_tokens,
    });
    let mut out = Vec::new();
    if let Some(choice) = chunk.choices.into_iter().next() {
        if let Some(reasoning) = choice.delta.reasoning_content {
            if !reasoning.is_empty() {
                out.push(StreamEvent::ReasoningDelta(reasoning));
            }
        }
        if let Some(content) = choice.delta.content {
            if !content.is_empty() {
                out.push(StreamEvent::ContentDelta(content));
            }
        }
        if let Some(tool_calls) = choice.delta.tool_calls {
            for tc in tool_calls {
                let args = tc
                    .function
                    .as_ref()
                    .and_then(|f| f.arguments.clone())
                    .unwrap_or_default();
                let name = tc.function.as_ref().and_then(|f| f.name.clone());
                out.push(StreamEvent::ToolCallDelta {
                    index: tc.index,
                    id: tc.id,
                    name,
                    arguments_delta: args,
                });
            }
        }
        if choice.finish_reason.is_some() {
            out.push(StreamEvent::Done(ChatResponse {
                message: Message::Assistant {
                    content: None,
                    tool_calls: None,
                },
                finish_reason: choice.finish_reason,
                usage: usage.unwrap_or_default(),
            }));
        }
    } else if let Some(usage) = usage {
        // Usage-only final chunk with empty choices — treat as Done so the
        // consumer unblocks even without finish_reason / [DONE].
        out.push(StreamEvent::Done(ChatResponse {
            message: Message::Assistant {
                content: None,
                tool_calls: None,
            },
            finish_reason: Some("stop".into()),
            usage,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_api_error_strips_json_and_adds_retry_after() {
        let body = r#"{"error":{"message":"Too many tokens per minute","code":"rate_limit"}}"#;
        let msg = format_api_error(429, Some(45), body);
        assert!(msg.contains("429"));
        assert!(msg.contains("Too many tokens per minute"));
        assert!(msg.contains("retry_after=45"));
        assert!(!msg.contains('{'));
    }

    #[test]
    fn gpt5_models_use_max_completion_tokens() {
        assert!(uses_max_completion_tokens("openai.gpt-5.6-sol"));
        assert!(uses_max_completion_tokens("openai.gpt-5.6-terra"));
        assert!(uses_max_completion_tokens("gpt-5.6-luna"));
        assert!(uses_max_completion_tokens("openai.gpt-5.3-codex"));
        assert!(!uses_max_completion_tokens("xai.grok-4.7"));
        assert!(!uses_max_completion_tokens("llama3.2"));
    }

    #[test]
    fn api_request_omits_max_tokens_for_gpt5() {
        let request = ChatRequest {
            model: "openai.gpt-5.6-sol".into(),
            messages: vec![],
            tools: vec![],
            temperature: 0.2,
            max_tokens: 1024,
            stream: false,
        };
        let body = build_api_request(&request, false);
        let json = serde_json::to_value(&body).unwrap();
        assert!(json.get("max_tokens").is_none());
        assert_eq!(json.get("max_completion_tokens").and_then(|v| v.as_u64()), Some(1024));
        assert!(json.get("temperature").is_none());
        assert!(json.get("reasoning_effort").is_none());
    }

    #[test]
    fn api_request_sets_reasoning_none_when_gpt5_has_tools() {
        let request = ChatRequest {
            model: "openai.gpt-5.6-terra".into(),
            messages: vec![],
            tools: vec![crate::ToolDefinition {
                tool_type: "function".into(),
                function: crate::FunctionDefinition {
                    name: "shell".into(),
                    description: "run".into(),
                    parameters: serde_json::json!({"type": "object"}),
                },
            }],
            temperature: 0.2,
            max_tokens: 1024,
            stream: false,
        };
        let body = build_api_request(&request, false);
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(
            json.get("reasoning_effort").and_then(|v| v.as_str()),
            Some("none")
        );
    }

    #[test]
    fn api_request_keeps_max_tokens_for_grok() {
        let request = ChatRequest {
            model: "xai.grok-4.7".into(),
            messages: vec![],
            tools: vec![],
            temperature: 0.2,
            max_tokens: 1024,
            stream: false,
        };
        let body = build_api_request(&request, false);
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json.get("max_tokens").and_then(|v| v.as_u64()), Some(1024));
        assert!(json.get("max_completion_tokens").is_none());
        let temp = json
            .get("temperature")
            .and_then(|v| v.as_f64())
            .expect("temperature present");
        assert!((temp - 0.2).abs() < 1e-6);
    }
}
