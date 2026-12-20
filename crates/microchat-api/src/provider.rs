//! Shared JSON protocol between the `microproviders` plugin and individual
//! LLM provider plugins. Provider plugins are pure translators: they never
//! receive API keys or perform HTTP requests themselves.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Placeholder substituted by `microproviders` using the provider's secret.
pub const PROVIDER_API_KEY_PLACEHOLDER: &str = "{{api_key}}";

/// One active `llm.provider` plugin reported by the host broker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHostEntry {
    pub identity: String,
    pub version: String,
    pub description: String,
}

/// Provider-specific manifest returned by `METHOD_PROVIDER_INFO`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderManifest {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    pub secret_key: String,
    pub default_model: String,
    #[serde(default)]
    pub models: Vec<String>,
}

/// One normalized chat message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMessage {
    pub role: String,
    pub content: String,
}

/// Normalized chat request sent to `METHOD_PROVIDER_BUILD_REQUEST`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChatRequest {
    #[serde(default)]
    pub model: Option<String>,
    pub messages: Vec<ProviderMessage>,
    pub conversation_id: String,
}

/// One HTTP header emitted by a provider request builder. Values may contain
/// [`PROVIDER_API_KEY_PLACEHOLDER`]; `microproviders` substitutes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHeader {
    pub name: String,
    pub value: String,
}

/// Provider-specific HTTP request. The common layer owns transport, auth,
/// user agent, timeouts, retries, and cancellation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHttpRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<ProviderHeader>,
    #[serde(default)]
    pub body: String,
}

/// HTTP result passed to `METHOD_PROVIDER_PARSE_RESPONSE`, including non-2xx
/// responses so the provider can extract its native error envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHttpResponse {
    pub status: u16,
    pub body: String,
}

/// Token usage reported by an LLM provider.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl ProviderUsage {
    pub fn normalized(mut self) -> Self {
        if self.total_tokens == 0 {
            self.total_tokens = self.prompt_tokens.saturating_add(self.completion_tokens);
        }
        self
    }
}

/// Normalized chat result returned by `METHOD_PROVIDER_PARSE_RESPONSE`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChatResponse {
    pub ok: bool,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub finish_reason: String,
    #[serde(default)]
    pub response_id: String,
    #[serde(default)]
    pub usage: ProviderUsage,
}

/// Stats for one completed llm chat request, prepared by `microproviders`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatRequestStats {
    pub provider_id: String,
    pub provider_name: String,
    pub requested_model: String,
    pub model: String,
    pub duration_ms: u64,
    pub attempts: u32,
    pub http_status: u16,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub tokens_per_second: f64,
    pub finish_reason: String,
    pub response_id: String,
}

/// Progress/result event for an asynchronous chat job, sent by a chat plugin
/// through the host notification callback.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatJobEvent {
    pub job_id: u64,
    pub session_id: u64,
    pub message_id: u64,
    #[serde(default)]
    pub stage: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub stats: Option<ChatRequestStats>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderDecodeError(pub String);

impl fmt::Display for ProviderDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid provider payload: {}", self.0)
    }
}

impl std::error::Error for ProviderDecodeError {}

pub fn encode_provider<T: Serialize>(value: &T) -> Result<Vec<u8>, ProviderDecodeError> {
    serde_json::to_vec(value).map_err(|e| ProviderDecodeError(e.to_string()))
}

pub fn decode_provider<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProviderDecodeError> {
    serde_json::from_slice(bytes).map_err(|e| ProviderDecodeError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_protocol_round_trips() {
        let manifest = ProviderManifest {
            id: "demo".into(),
            display_name: "Demo".into(),
            description: "demo provider".into(),
            secret_key: "demo".into(),
            default_model: "demo-model".into(),
            models: vec!["demo-model".into()],
        };
        let bytes = encode_provider(&manifest).unwrap();
        assert_eq!(decode_provider::<ProviderManifest>(&bytes).unwrap(), manifest);

        let request = ProviderChatRequest {
            model: None,
            messages: vec![ProviderMessage {
                role: "user".into(),
                content: "hello".into(),
            }],
            conversation_id: "ses_test".into(),
        };
        let bytes = encode_provider(&request).unwrap();
        assert_eq!(
            decode_provider::<ProviderChatRequest>(&bytes).unwrap(),
            request
        );
    }
}
