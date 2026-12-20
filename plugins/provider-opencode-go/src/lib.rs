use microchat_sdk::*;
use serde_json::{json, Value};

const CHAT_URL: &str = "https://opencode.ai/inference/go/openai/v1/chat/completions";
const DEFAULT_MODEL: &str = "deepseek-v4.1-flash";

fn manifest() -> ProviderManifest {
    ProviderManifest {
        id: "opencode-go".into(),
        display_name: "OpenCode Go".into(),
        description: "OpenCode Go subscription models via the OpenCode inference gateway".into(),
        secret_key: "opencode-go".into(),
        default_model: DEFAULT_MODEL.into(),
        models: vec![
            "deepseek-v4.1-flash".into(),
            "deepseek-v4-pro".into(),
            "glm-5.4".into(),
            "kimi-k3".into(),
            "claude-haiku-5-5".into(),
        ],
    }
}

fn build_request(request: &ProviderChatRequest) -> Result<ProviderHttpRequest, PluginError> {
    if request.conversation_id.is_empty()
        || request.conversation_id.len() > 256
        || !request
            .conversation_id
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err(PluginError::invalid_argument(
            "OpenCode Go requires a printable ASCII session id up to 256 characters",
        ));
    }
    let model = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(DEFAULT_MODEL);
    let messages: Vec<Value> = request
        .messages
        .iter()
        .map(|message| json!({"role": message.role, "content": message.content}))
        .collect();
    let body = json!({
        "model": model,
        "messages": messages,
        "stream": false,
    });
    let body = serde_json::to_string(&body)
        .map_err(|e| PluginError::error(format!("encode OpenCode Go request: {e}")))?;
    Ok(ProviderHttpRequest {
        method: "POST".into(),
        url: CHAT_URL.into(),
        headers: vec![
            ProviderHeader {
                name: "Content-Type".into(),
                value: "application/json".into(),
            },
            ProviderHeader {
                name: "Authorization".into(),
                value: format!("Bearer {PROVIDER_API_KEY_PLACEHOLDER}"),
            },
            ProviderHeader {
                name: "x-opencode-session".into(),
                value: request.conversation_id.clone(),
            },
        ],
        body,
    })
}

fn error_message(value: &Value, status: u16, raw_body: &str) -> String {
    let detail = value
        .get("error")
        .and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .or_else(|| error.get("type").and_then(Value::as_str))
        })
        .or_else(|| value.get("message").and_then(Value::as_str))
        .unwrap_or_else(|| {
            let trimmed = raw_body.trim();
            if trimmed.is_empty() {
                "request failed"
            } else {
                trimmed
            }
        });
    let detail = if detail.len() > 300 {
        let mut end = 300;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        &detail[..end]
    } else {
        detail
    };
    format!("OpenCode Go HTTP {status}: {detail}")
}

fn parse_usage(parsed: &Value) -> ProviderUsage {
    let usage = parsed.get("usage");
    let field = |value: Option<&Value>, key: &str| {
        value
            .and_then(|v| v.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let detail = |key: &str| usage.and_then(|u| u.get(key));
    let prompt_tokens = field(usage, "prompt_tokens");
    let completion_tokens = field(usage, "completion_tokens");
    let total_tokens = field(usage, "total_tokens");
    let cached_tokens = detail("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| field(usage, "prompt_cache_hit_tokens"));
    let reasoning_tokens = detail("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    ProviderUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cached_tokens,
        reasoning_tokens,
    }
    .normalized()
}

fn parse_response(response: &ProviderHttpResponse) -> ProviderChatResponse {
    let parsed: Value = match serde_json::from_str(&response.body) {
        Ok(value) => value,
        Err(_) => {
            return ProviderChatResponse {
                ok: false,
                content: String::new(),
                error: error_message(&Value::Null, response.status, &response.body),
                model: String::new(),
                finish_reason: String::new(),
                response_id: String::new(),
                usage: ProviderUsage::default(),
            }
        }
    };
    if !(200..300).contains(&response.status) {
        return ProviderChatResponse {
            ok: false,
            content: String::new(),
            error: error_message(&parsed, response.status, &response.body),
            model: String::new(),
            finish_reason: String::new(),
            response_id: String::new(),
            usage: ProviderUsage::default(),
        };
    }
    if let Some(error) = parsed.get("error").filter(|error| !error.is_null()) {
        let message = error_message(&parsed, response.status, &response.body);
        let _ = error;
        return ProviderChatResponse {
            ok: false,
            content: String::new(),
            error: message,
            model: String::new(),
            finish_reason: String::new(),
            response_id: String::new(),
            usage: ProviderUsage::default(),
        };
    }
    let message = parsed
        .pointer("/choices/0/message")
        .cloned()
        .unwrap_or(Value::Null);
    let content = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    if content.trim().is_empty() {
        return ProviderChatResponse {
            ok: false,
            content: String::new(),
            error: "OpenCode Go returned an empty reply".into(),
            model: String::new(),
            finish_reason: String::new(),
            response_id: String::new(),
            usage: ProviderUsage::default(),
        };
    }
    ProviderChatResponse {
        ok: true,
        content,
        error: String::new(),
        model: parsed
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MODEL)
            .to_string(),
        finish_reason: parsed
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        response_id: parsed
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        usage: parse_usage(&parsed),
    }
}

struct OpenCodeGo;

impl Plugin for OpenCodeGo {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "OpenCode Go provider plugin initialized");
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_LLM_PROVIDER, METHOD_PROVIDER_INFO) => {
                encode_provider(&manifest()).map_err(|e| PluginError::error(e.to_string()))
            }
            (CAP_LLM_PROVIDER, METHOD_PROVIDER_BUILD_REQUEST) => {
                let request = decode_provider::<ProviderChatRequest>(ctx.input)
                    .map_err(|e| PluginError::invalid_argument(e.to_string()))?;
                let output = build_request(&request)?;
                encode_provider(&output).map_err(|e| PluginError::error(e.to_string()))
            }
            (CAP_LLM_PROVIDER, METHOD_PROVIDER_PARSE_RESPONSE) => {
                let response = decode_provider::<ProviderHttpResponse>(ctx.input)
                    .map_err(|e| PluginError::invalid_argument(e.to_string()))?;
                let output = parse_response(&response);
                encode_provider(&output).map_err(|e| PluginError::error(e.to_string()))
            }
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "OpenCode Go provider supports llm.provider info/build_request/parse_response",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "OpenCode Go provider plugin shutdown");
    }
}

export_plugin!(
    plugin: OpenCodeGo,
    name: "microchat.providers.opencode-go",
    version: env!("CARGO_PKG_VERSION"),
    description: "OpenCode Go provider plugin (specifics only; requires microproviders)",
    provided: CAP_LLM_PROVIDER,
    requested: 0
);

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> ProviderChatRequest {
        ProviderChatRequest {
            model: None,
            messages: vec![ProviderMessage {
                role: "user".into(),
                content: "hello".into(),
            }],
            conversation_id: "ses_test123".into(),
        }
    }

    #[test]
    fn builds_documented_chat_request() {
        let request = build_request(&sample_request()).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, CHAT_URL);
        assert_eq!(request.url, "https://opencode.ai/inference/go/openai/v1/chat/completions");
        let auth = request
            .headers
            .iter()
            .find(|header| header.name == "Authorization")
            .unwrap();
        assert_eq!(auth.value, "Bearer {{api_key}}");
        let session = request
            .headers
            .iter()
            .find(|header| header.name == "x-opencode-session")
            .unwrap();
        assert_eq!(session.value, "ses_test123");
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["model"], "deepseek-v4.1-flash");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hello");
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn accepts_custom_model_and_rejects_bad_session() {
        let mut request = sample_request();
        request.model = Some("kimi-k3".into());
        let built = build_request(&request).unwrap();
        let body: Value = serde_json::from_str(&built.body).unwrap();
        assert_eq!(body["model"], "kimi-k3");
        request.conversation_id = "bad\nsession".into();
        assert!(build_request(&request).is_err());
    }

    #[test]
    fn parses_success_and_error_responses() {
        let success = parse_response(&ProviderHttpResponse {
            status: 200,
            body: json!({
                "id": "chatcmpl-123",
                "model": "deepseek-v4.1-flash",
                "choices": [{
                    "message": {"role": "assistant", "content": "hi there"},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 30,
                    "total_tokens": 150,
                    "prompt_tokens_details": {"cached_tokens": 64},
                    "completion_tokens_details": {"reasoning_tokens": 7}
                }
            })
            .to_string(),
        });
        assert!(success.ok);
        assert_eq!(success.content, "hi there");
        assert_eq!(success.model, "deepseek-v4.1-flash");
        assert_eq!(success.finish_reason, "stop");
        assert_eq!(success.response_id, "chatcmpl-123");
        assert_eq!(success.usage.prompt_tokens, 120);
        assert_eq!(success.usage.completion_tokens, 30);
        assert_eq!(success.usage.total_tokens, 150);
        assert_eq!(success.usage.cached_tokens, 64);
        assert_eq!(success.usage.reasoning_tokens, 7);

        let normalized = parse_response(&ProviderHttpResponse {
            status: 200,
            body: json!({
                "id": "chatcmpl-456",
                "choices": [{
                    "message": {"role": "assistant", "content": "hi again"},
                    "finish_reason": "length"
                }],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 25,
                    "prompt_cache_hit_tokens": 40
                }
            })
            .to_string(),
        });
        assert!(normalized.ok);
        assert_eq!(normalized.finish_reason, "length");
        assert_eq!(normalized.response_id, "chatcmpl-456");
        assert_eq!(normalized.usage.total_tokens, 125);
        assert_eq!(normalized.usage.cached_tokens, 40);
        assert_eq!(normalized.usage.clone().normalized().total_tokens, 125);

        let entitlement = parse_response(&ProviderHttpResponse {
            status: 403,
            body: json!({
                "type": "error",
                "error": {
                    "type": "EntitlementError",
                    "message": "OpenCode Go subscription required."
                }
            })
            .to_string(),
        });
        assert!(!entitlement.ok);
        assert!(entitlement.error.contains("OpenCode Go subscription required."));
        assert!(entitlement.error.contains("403"));
        assert_eq!(entitlement.finish_reason, "");
        assert_eq!(entitlement.response_id, "");
        assert_eq!(entitlement.usage, ProviderUsage::default());

        let empty = parse_response(&ProviderHttpResponse {
            status: 200,
            body: json!({"choices": [{"message": {"content": ""}}]}).to_string(),
        });
        assert!(!empty.ok);
        assert_eq!(empty.finish_reason, "");
        assert_eq!(empty.response_id, "");
        assert_eq!(empty.usage, ProviderUsage::default());
    }
}
