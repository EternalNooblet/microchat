use microchat_sdk::*;
use serde_json::{json, Value};

const CHAT_URL: &str = "https://api.commandcode.ai/provider/v1/chat/completions";
const DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";

fn manifest() -> ProviderManifest {
    ProviderManifest {
        id: "commandcode-goat".into(),
        display_name: "CommandCode GOAT".into(),
        description: "CommandCode GOAT plan models via the CommandCode Provider API".into(),
        secret_key: "commandcode-goat".into(),
        default_model: DEFAULT_MODEL.into(),
        models: vec![
            "deepseek/deepseek-v4.1-flash".into(),
            "deepseek/deepseek-v4-flash".into(),
            "moonshotai/Kimi-K3".into(),
            "gpt-6-luna".into(),
            "Qwen/Qwen3.8-Max".into(),
        ],
    }
}

fn build_request(request: &ProviderChatRequest) -> Result<ProviderHttpRequest, PluginError> {
    if request.conversation_id.is_empty()
        || request.conversation_id.len() > 256
        || request.conversation_id.eq_ignore_ascii_case("null")
        || request.conversation_id.eq_ignore_ascii_case("undefined")
        || !request
            .conversation_id
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err(PluginError::invalid_argument(
            "CommandCode requires a stable printable ASCII session id up to 256 characters",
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
        .map_err(|e| PluginError::error(format!("encode CommandCode request: {e}")))?;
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
                name: "CommandCode-Session-Id".into(),
                value: request.conversation_id.clone(),
            },
        ],
        body,
    })
}

fn error_message(value: &Value, status: u16, raw_body: &str) -> String {
    let mut detail = value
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
        })
        .to_string();
    if let Some(code) = value
        .pointer("/error/code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
    {
        detail = format!("{detail} ({code})");
    }
    let detail = if detail.len() > 300 {
        let mut end = 300;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail[..end].to_string()
    } else {
        detail
    };
    format!("CommandCode GOAT HTTP {status}: {detail}")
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
    if parsed.get("error").is_some_and(|error| !error.is_null()) {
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
            error: "CommandCode GOAT returned an empty reply".into(),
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

struct CommandCodeGoat;

impl Plugin for CommandCodeGoat {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "CommandCode GOAT provider plugin initialized");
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
                "CommandCode GOAT provider supports llm.provider info/build_request/parse_response",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "CommandCode GOAT provider plugin shutdown");
    }
}

export_plugin!(
    plugin: CommandCodeGoat,
    name: "microchat.providers.commandcode-goat",
    version: env!("CARGO_PKG_VERSION"),
    description: "CommandCode GOAT provider plugin (specifics only; requires microproviders)",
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
        assert_eq!(request.url, "https://api.commandcode.ai/provider/v1/chat/completions");
        let auth = request
            .headers
            .iter()
            .find(|header| header.name == "Authorization")
            .unwrap();
        assert_eq!(auth.value, "Bearer {{api_key}}");
        let session = request
            .headers
            .iter()
            .find(|header| header.name == "CommandCode-Session-Id")
            .unwrap();
        assert_eq!(session.value, "ses_test123");
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["model"], "deepseek/deepseek-v4.1-flash");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hello");
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn accepts_custom_model_and_rejects_invalid_session() {
        let mut request = sample_request();
        request.model = Some("moonshotai/Kimi-K3".into());
        let built = build_request(&request).unwrap();
        let body: Value = serde_json::from_str(&built.body).unwrap();
        assert_eq!(body["model"], "moonshotai/Kimi-K3");
        request.conversation_id = "null".into();
        assert!(build_request(&request).is_err());
        request.conversation_id = "x".repeat(257);
        assert!(build_request(&request).is_err());
    }

    #[test]
    fn parses_openai_and_anthropic_error_envelopes() {
        let success = parse_response(&ProviderHttpResponse {
            status: 200,
            body: json!({
                "id": "chatcmpl-abc",
                "model": "deepseek/deepseek-v4.1-flash",
                "choices": [{
                    "message": {"role": "assistant", "content": "hi there"},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 80,
                    "completion_tokens": 20,
                    "total_tokens": 100,
                    "prompt_tokens_details": {"cached_tokens": 16},
                    "completion_tokens_details": {"reasoning_tokens": 4}
                }
            })
            .to_string(),
        });
        assert!(success.ok);
        assert_eq!(success.content, "hi there");
        assert_eq!(success.finish_reason, "stop");
        assert_eq!(success.response_id, "chatcmpl-abc");
        assert_eq!(success.usage.prompt_tokens, 80);
        assert_eq!(success.usage.completion_tokens, 20);
        assert_eq!(success.usage.total_tokens, 100);
        assert_eq!(success.usage.cached_tokens, 16);
        assert_eq!(success.usage.reasoning_tokens, 4);

        let normalized = parse_response(&ProviderHttpResponse {
            status: 200,
            body: json!({
                "id": "chatcmpl-def",
                "choices": [{
                    "message": {"role": "assistant", "content": "hi again"},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 60,
                    "completion_tokens": 15,
                    "prompt_cache_hit_tokens": 8
                }
            })
            .to_string(),
        });
        assert!(normalized.ok);
        assert_eq!(normalized.finish_reason, "stop");
        assert_eq!(normalized.response_id, "chatcmpl-def");
        assert_eq!(normalized.usage.total_tokens, 75);
        assert_eq!(normalized.usage.cached_tokens, 8);
        assert_eq!(normalized.usage.clone().normalized().total_tokens, 75);

        let upgrade = parse_response(&ProviderHttpResponse {
            status: 403,
            body: json!({
                "error": {
                    "message": "Provider API requires a paid plan.",
                    "type": "permission_error",
                    "code": "upgrade_required"
                }
            })
            .to_string(),
        });
        assert!(!upgrade.ok);
        assert!(upgrade.error.contains("Provider API requires a paid plan."));
        assert!(upgrade.error.contains("upgrade_required"));
        assert_eq!(upgrade.finish_reason, "");
        assert_eq!(upgrade.response_id, "");
        assert_eq!(upgrade.usage, ProviderUsage::default());

        let session = parse_response(&ProviderHttpResponse {
            status: 400,
            body: json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "This request has no session id."
                }
            })
            .to_string(),
        });
        assert!(!session.ok);
        assert!(session.error.contains("no session id"));
        assert_eq!(session.finish_reason, "");
        assert_eq!(session.response_id, "");
        assert_eq!(session.usage, ProviderUsage::default());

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
