use async_trait::async_trait;
use max_core::errors::{MaxError, Result};
use max_core::models::{FunctionCall, Message, ToolCall};
use max_core::traits::{ModelProvider, ModelResponse};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Value};

const MAX_API_RETRIES: u32 = 3;
const API_RETRY_BASE_MS: u64 = 1000;

pub struct GenericOpenAIProvider {
    name: String,
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
}

impl GenericOpenAIProvider {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl ModelProvider for GenericOpenAIProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        stream: bool,
    ) -> Result<ModelResponse> {
        let endpoint = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", self.api_key))
                .map_err(|e| MaxError::Provider(e.to_string()))?,
        );

        let mut payload = json!({
            "model": self.model,
            "messages": messages,
        });

        if !tools.is_empty() {
            payload["tools"] = json!(tools);
        }

        if stream {
            payload["stream"] = json!(true);
        }

        // API call with retry logic
        let mut last_err: Option<MaxError> = None;
        let mut resp = None;

        for attempt in 0..=MAX_API_RETRIES {
            match self
                .client
                .post(&endpoint)
                .headers(headers.clone())
                .json(&payload)
                .send()
                .await
            {
                Ok(r) => {
                    if r.status().is_success() {
                        resp = Some(r);
                        break;
                    } else {
                        last_err = Some(MaxError::Provider(format!(
                            "API returned: {}",
                            r.status()
                        )));
                    }
                }
                Err(e) => {
                    last_err = Some(MaxError::Provider(e.to_string()));
                }
            }

            let _ = tokio::time::sleep(
                std::time::Duration::from_millis(API_RETRY_BASE_MS * 2u64.pow(attempt)),
            ).await;
        }

        let resp = match resp {
            Some(r) => r,
            None => {
                return Err(last_err.unwrap_or_else(|| MaxError::Provider("Max retries exceeded".to_string())))
            }
        };

        if !resp.status().is_success() {
            let error_text = resp.text().await.unwrap_or_default();
            return Err(MaxError::Provider(format!("API Error: {}", error_text)));
        }

        if stream {
            // Handle streaming: read NDJSON response
            let whole_resp = resp.text().await.unwrap_or_default();
            let mut full_text = String::new();
            let mut full_reasoning: Option<String> = None;
            let mut prompt_tokens: Option<u64> = None;
            let mut completion_tokens: Option<u64> = None;
            let mut tool_calls = Vec::new();

            for line in whole_resp.lines() {
                let line = line.trim();
                if line.is_empty() || !line.starts_with("data: ") {
                    continue;
                }
                let data = &line[6..];
                if data == "[DONE]" {
                    break;
                }

                if let Ok(json_val) = serde_json::from_str::<Value>(data) {
                    if let Some(choices) = json_val.get("choices").and_then(|c| c.get(0)) {
                        if let Some(delta) = choices.get("delta") {
                            if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                                full_text.push_str(content);
                            }
                            if let Some(reasoning) = delta.get("reasoning").and_then(|r| r.as_str()) {
                                full_reasoning.get_or_insert_with(|| reasoning.to_string());
                            }
                        }
                        if let Some(usage) = json_val.get("usage") {
                            prompt_tokens = usage.get("prompt_tokens").and_then(|t| t.as_u64());
                            completion_tokens = usage.get("completion_tokens").and_then(|t| t.as_u64());
                        }
                    }
                }
            }

            // Simple tool call extraction from delta (basic)
            let mut final_tool_calls: Vec<ToolCall> = Vec::new();

            Ok(ModelResponse {
                text: if full_text.is_empty() {
                    None
                } else {
                    Some(full_text)
                },
                tool_calls,
                reasoning: full_reasoning,
                prompt_tokens,
                completion_tokens,
            })
        } else {
            // Handle non-streaming response
            let body: Value = resp
                .json()
                .await
                .map_err(|e| MaxError::Provider(e.to_string()))?;

            let choice = body
                .get("choices")
                .and_then(|c| c.get(0))
                .ok_or_else(|| MaxError::Provider("Empty choices in response".to_string()))?;

            let message_val = choice
                .get("message")
                .ok_or_else(|| MaxError::Provider("No message in choice".to_string()))?;

            let text = message_val
                .get("content")
                .and_then(|c| c.as_str())
                .map(|s| s.to_string());

            let reasoning = message_val
                .get("reasoning")
                .or_else(|| message_val.get("reasoning_content"))
                .and_then(|r| r.as_str())
                .map(|s| s.to_string());

            let mut tool_calls = Vec::new();
            if let Some(tcs) = message_val.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tcs {
                    if let (Some(id), Some(fn_obj)) = (
                        tc.get("id").and_then(|i| i.as_str()),
                        tc.get("function"),
                    ) {
                        if let (Some(name), Some(args)) = (
                            fn_obj.get("name").and_then(|n| n.as_str()),
                            fn_obj.get("arguments").and_then(|a| a.as_str()),
                        ) {
                            tool_calls.push(ToolCall {
                                id: id.to_string(),
                                call_type: "function".to_string(),
                                function: FunctionCall {
                                    name: name.to_string(),
                                    arguments: args.to_string(),
                                },
                            });
                        }
                    }
                }
            }

            let prompt_tokens = body
                .get("usage")
                .and_then(|u| u.get("prompt_tokens"))
                .and_then(|t| t.as_u64());

            let completion_tokens = body
                .get("usage")
                .and_then(|u| u.get("completion_tokens"))
                .and_then(|t| t.as_u64());

            Ok(ModelResponse {
                text,
                tool_calls,
                reasoning,
                prompt_tokens,
                completion_tokens,
            })
        }
    }
}