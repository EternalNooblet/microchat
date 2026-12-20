use microchat_sdk::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static CONVERSATION_COUNTER: AtomicU64 = AtomicU64::new(0);

struct ChatSession {
    conversation_id: String,
    history: Vec<ProviderMessage>,
}

struct ProviderChoice {
    identity: String,
    manifest: ProviderManifest,
    secret_set: bool,
}

fn new_conversation_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let counter = CONVERSATION_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("ses_{:x}{:x}{:x}", std::process::id(), nanos, counter)
}

fn host_parts_call(
    ctx: &CallContext<'_>,
    capability: u32,
    parts: &[&[u8]],
) -> Result<Vec<u8>, PluginError> {
    let payload = encode_parts(parts);
    ctx.host
        .call_blocking(ctx.invocation_id, capability, &payload)
        .map_err(PluginError::from)
}

fn list_providers(ctx: &CallContext<'_>) -> Result<Vec<ProviderHostEntry>, PluginError> {
    let bytes = host_parts_call(ctx, HOST_CAP_PROVIDER, &[b"list"])?;
    decode_provider::<Vec<ProviderHostEntry>>(&bytes)
        .map_err(|e| PluginError::error(e.to_string()))
}

fn broker_call(
    ctx: &CallContext<'_>,
    identity: &str,
    method: u32,
    payload: &[u8],
) -> Result<Vec<u8>, PluginError> {
    let method_text = method.to_string();
    host_parts_call(
        ctx,
        HOST_CAP_PROVIDER,
        &[b"call", identity.as_bytes(), method_text.as_bytes(), payload],
    )
}

fn provider_info(ctx: &CallContext<'_>, identity: &str) -> Result<ProviderManifest, PluginError> {
    let bytes = broker_call(ctx, identity, METHOD_PROVIDER_INFO, &[])?;
    decode_provider::<ProviderManifest>(&bytes).map_err(|e| PluginError::error(e.to_string()))
}

fn get_secret(ctx: &CallContext<'_>, key: &str) -> Result<Option<String>, PluginError> {
    let payload = encode_parts(&[key.as_bytes()]);
    match ctx.host.call_blocking(ctx.invocation_id, HOST_CAP_SECRETS, &payload) {
        Ok(bytes) => Ok(Some(
            String::from_utf8_lossy(&bytes).trim().to_string(),
        )),
        Err(HostCallError::Host { status, .. }) if status == STATUS_NOT_FOUND => Ok(None),
        Err(error) => Err(PluginError::from(error)),
    }
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn valid_header_value(value: &str) -> bool {
    !value.bytes().any(|b| b == b'\r' || b == b'\n' || b < 0x20)
}

fn sleep_cancellable(ctx: &CallContext<'_>, duration: Duration) -> Result<(), PluginError> {
    let deadline = std::time::Instant::now() + duration;
    loop {
        if ctx.host.is_cancelled(ctx.invocation_id) {
            return Err(PluginError::cancelled("cancelled"));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(());
        }
        let remaining = deadline - now;
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

fn http_call_with_retries(
    ctx: &CallContext<'_>,
    payload: &[u8],
) -> Result<Vec<u8>, PluginError> {
    let mut attempt = 0u32;
    loop {
        if ctx.host.is_cancelled(ctx.invocation_id) {
            return Err(PluginError::cancelled("cancelled"));
        }
        match ctx.host.call_blocking(ctx.invocation_id, HOST_CAP_HTTP, payload) {
            Ok(bytes) => {
                let parts = decode_parts(&bytes).map_err(|e| {
                    PluginError::error(format!("malformed HTTP response: {e}"))
                })?;
                if parts.len() < 3 {
                    return Err(PluginError::error(
                        "host HTTP response is missing status/headers/body",
                    ));
                }
                let status = std::str::from_utf8(&parts[0])
                    .ok()
                    .and_then(|value| value.parse::<u16>().ok())
                    .unwrap_or(0);
                if matches!(status, 429 | 500 | 502 | 503 | 504) && attempt < 2 {
                    attempt += 1;
                    sleep_cancellable(ctx, Duration::from_millis(250 * attempt as u64))?;
                    continue;
                }
                return Ok(bytes);
            }
            Err(HostCallError::Cancelled) => {
                return Err(PluginError::cancelled("host HTTP call cancelled"))
            }
            Err(HostCallError::Host { status, message }) if status == STATUS_CANCELLED => {
                return Err(PluginError::new(STATUS_CANCELLED, message))
            }
            Err(error) => return Err(PluginError::from(error)),
        }
    }
}

struct MicroProviders {
    sessions: HashMap<u64, ChatSession>,
    selected_provider: Option<String>,
    selected_model: Option<String>,
}

impl MicroProviders {
    fn discover(
        &self,
        ctx: &CallContext<'_>,
        check_secrets: bool,
    ) -> Result<Vec<ProviderChoice>, PluginError> {
        let entries = list_providers(ctx)?;
        let mut choices = Vec::new();
        for entry in entries {
            match provider_info(ctx, &entry.identity) {
                Ok(manifest) => {
                    let secret_set = if check_secrets {
                        get_secret(ctx, &manifest.secret_key)?.is_some()
                    } else {
                        false
                    };
                    choices.push(ProviderChoice {
                        identity: entry.identity,
                        manifest,
                        secret_set,
                    });
                }
                Err(error) => {
                    ctx.host.log(
                        2,
                        format!(
                            "provider plugin {} could not be imported: {}",
                            entry.identity, error.message
                        ),
                    );
                }
            }
        }
        Ok(choices)
    }

    fn chat(
        &mut self,
        ctx: &CallContext<'_>,
        input: &[u8],
    ) -> Result<Vec<u8>, PluginError> {
        let text = String::from_utf8_lossy(input).into_owned();
        let choices = self.discover(ctx, false)?;
        if choices.is_empty() {
            return Err(PluginError::error(
                "No active provider plugins. Approve and enable a provider plugin, then use /providers.",
            ));
        }
        let chosen = if let Some(selected) = &self.selected_provider {
            let found = choices
                .iter()
                .find(|choice| {
                    choice.manifest.id == *selected || choice.identity == *selected
                })
                .ok_or_else(|| {
                    PluginError::error(format!(
                        "Selected provider '{selected}' is not active. Use /providers."
                    ))
                })?;
            ProviderChoice {
                identity: found.identity.clone(),
                manifest: found.manifest.clone(),
                secret_set: false,
            }
        } else {
            let mut selected = None;
            for choice in &choices {
                if get_secret(ctx, &choice.manifest.secret_key)?.is_some() {
                    selected = Some(ProviderChoice {
                        identity: choice.identity.clone(),
                        manifest: choice.manifest.clone(),
                        secret_set: true,
                    });
                    break;
                }
            }
            selected.ok_or_else(|| {
                PluginError::error(
                    "No configured provider API key found. Use /providers and /key <name>.",
                )
            })?
        };

        let api_key = get_secret(ctx, &chosen.manifest.secret_key)?.ok_or_else(|| {
            PluginError::error(format!(
                "API key for {} is not set. Use /key {}.",
                chosen.manifest.display_name, chosen.manifest.secret_key
            ))
        })?;
        if api_key.is_empty() || !valid_header_value(&api_key) {
            return Err(PluginError::error(format!(
                "API key for {} is invalid. Use /key {} to set it again.",
                chosen.manifest.display_name, chosen.manifest.secret_key
            )));
        }

        let session = self.sessions.entry(ctx.session_id).or_insert_with(|| ChatSession {
            conversation_id: new_conversation_id(),
            history: Vec::new(),
        });
        let conversation_id = session.conversation_id.clone();
        let mut messages = session.history.clone();
        messages.push(ProviderMessage {
            role: "user".into(),
            content: text.clone(),
        });
        let model = self.selected_model.clone();
        let request = ProviderChatRequest {
            model,
            messages,
            conversation_id: conversation_id.clone(),
        };
        let request_bytes = encode_provider(&request)
            .map_err(|e| PluginError::error(e.to_string()))?;
        let spec_bytes =
            broker_call(ctx, &chosen.identity, METHOD_PROVIDER_BUILD_REQUEST, &request_bytes)?;
        let spec = decode_provider::<ProviderHttpRequest>(&spec_bytes)
            .map_err(|e| PluginError::error(e.to_string()))?;

        let url = spec.url.replace(PROVIDER_API_KEY_PLACEHOLDER, &api_key);
        let mut headers = Vec::new();
        let mut has_user_agent = false;
        for header in spec.headers {
            if !valid_header_name(&header.name) || !valid_header_value(&header.value) {
                return Err(PluginError::error(format!(
                    "{} returned an invalid HTTP header",
                    chosen.manifest.display_name
                )));
            }
            if header.name.eq_ignore_ascii_case("user-agent") {
                has_user_agent = true;
            }
            headers.push((
                header.name.clone(),
                header.value.replace(PROVIDER_API_KEY_PLACEHOLDER, &api_key),
            ));
        }
        if !has_user_agent {
            headers.push((
                "User-Agent".to_string(),
                format!("microchat/{} (provider {})", env!("CARGO_PKG_VERSION"), chosen.manifest.id),
            ));
        }
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            && !spec.body.is_empty()
        {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        let headers_block = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        let payload = encode_parts(&[
            spec.method.as_bytes(),
            url.as_bytes(),
            headers_block.as_bytes(),
            spec.body.as_bytes(),
        ]);
        let response_bytes = http_call_with_retries(ctx, &payload)?;
        let response_parts = decode_parts(&response_bytes).map_err(|e| {
            PluginError::error(format!("malformed HTTP response: {e}"))
        })?;
        if response_parts.len() < 3 {
            return Err(PluginError::error(
                "host HTTP response is missing status/headers/body",
            ));
        }
        let status = std::str::from_utf8(&response_parts[0])
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(0);
        let body = String::from_utf8_lossy(&response_parts[2]).into_owned();
        let parse_payload = encode_provider(&ProviderHttpResponse { status, body })
            .map_err(|e| PluginError::error(e.to_string()))?;
        let result_bytes =
            broker_call(ctx, &chosen.identity, METHOD_PROVIDER_PARSE_RESPONSE, &parse_payload)?;
        let result = decode_provider::<ProviderChatResponse>(&result_bytes)
            .map_err(|e| PluginError::error(e.to_string()))?;
        if !result.ok {
            return Err(PluginError::error(format!(
                "{}: {}",
                chosen.manifest.display_name,
                if result.error.is_empty() {
                    "provider request failed"
                } else {
                    result.error.as_str()
                }
            )));
        }
        if result.content.trim().is_empty() {
            return Err(PluginError::error(format!(
                "{}: provider returned an empty reply",
                chosen.manifest.display_name
            )));
        }
        if let Some(session) = self.sessions.get_mut(&ctx.session_id) {
            session.history.push(ProviderMessage {
                role: "user".into(),
                content: text,
            });
            session.history.push(ProviderMessage {
                role: "assistant".into(),
                content: result.content.clone(),
            });
        }
        ctx.host.log(
            1,
            format!(
                "provider chat completed via {} ({})",
                chosen.manifest.id, chosen.identity
            ),
        );
        Ok(result.content.into_bytes())
    }

    fn control(
        &mut self,
        ctx: &CallContext<'_>,
        input: &[u8],
    ) -> Result<Vec<u8>, PluginError> {
        let text = String::from_utf8_lossy(input).trim().to_string();
        let mut parts = text.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or_default();
        let argument = parts.next().map(str::trim).filter(|arg| !arg.is_empty());
        match command {
            "providers" | "list" => {
                let choices = self.discover(ctx, true)?;
                let current_id = self
                    .selected_provider
                    .clone()
                    .or_else(|| {
                        choices
                            .iter()
                            .find(|choice| choice.secret_set)
                            .map(|choice| choice.manifest.id.clone())
                    });
                let mut lines = Vec::new();
                if choices.is_empty() {
                    lines.push(
                        "No active provider plugins. Approve and enable a provider plugin."
                            .to_string(),
                    );
                } else {
                    for choice in &choices {
                        let marker = if current_id.as_deref() == Some(choice.manifest.id.as_str()) {
                            "*"
                        } else {
                            " "
                        };
                        let key = if choice.secret_set { "set" } else { "missing" };
                        lines.push(format!(
                            "{marker} {} — {} — key: {key} — default model: {}",
                            choice.manifest.id,
                            choice.manifest.display_name,
                            choice.manifest.default_model
                        ));
                        lines.push(format!(
                            "    plugin: {}  /key {}",
                            choice.identity, choice.manifest.secret_key
                        ));
                    }
                    if let Some(model) = &self.selected_model {
                        lines.push(format!("model override: {model}"));
                    }
                }
                Ok(lines.join("\n").into_bytes())
            }
            "provider" => {
                let Some(target) = argument else {
                    return Err(PluginError::invalid_argument("usage: /provider <id>"));
                };
                let choices = self.discover(ctx, false)?;
                let Some(choice) = choices.iter().find(|choice| {
                    choice.manifest.id == target || choice.identity == target
                }) else {
                    let available = choices
                        .iter()
                        .map(|choice| choice.manifest.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(PluginError::error(format!(
                        "Provider '{target}' is not active.{}",
                        if available.is_empty() {
                            String::new()
                        } else {
                            format!(" Available: {available}")
                        }
                    )));
                };
                self.selected_provider = Some(choice.manifest.id.clone());
                self.selected_model = None;
                Ok(format!(
                    "Selected provider: {} ({}), default model: {}",
                    choice.manifest.display_name,
                    choice.manifest.id,
                    choice.manifest.default_model
                )
                .into_bytes())
            }
            "model" => {
                let Some(model) = argument else {
                    return Err(PluginError::invalid_argument("usage: /model <model id>"));
                };
                if model.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
                    return Err(PluginError::invalid_argument(
                        "model id must not contain whitespace",
                    ));
                }
                self.selected_model = Some(model.to_string());
                let provider = self
                    .selected_provider
                    .clone()
                    .unwrap_or_else(|| "auto".to_string());
                Ok(format!("Selected model: {model} (provider: {provider})").into_bytes())
            }
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "unsupported provider control command",
            )),
        }
    }
}

impl Plugin for MicroProvidersPlugin {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "microproviders initialized");
        Ok(Self {
            inner: MicroProviders {
                sessions: HashMap::new(),
                selected_provider: None,
                selected_model: None,
            },
        })
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_CHAT_MESSAGE, METHOD_CHAT_SEND) => self.inner.chat(ctx, ctx.input),
            (CAP_CHAT_MESSAGE, METHOD_CHAT_CONTROL) => self.inner.control(ctx, ctx.input),
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "microproviders supports chat.message methods send and control",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "microproviders shutdown");
    }
}

struct MicroProvidersPlugin {
    inner: MicroProviders,
}

export_plugin!(
    plugin: MicroProvidersPlugin,
    name: "microchat.microproviders",
    version: env!("CARGO_PKG_VERSION"),
    description: "Common LLM provider host that imports provider plugins and routes chat",
    provided: CAP_CHAT_MESSAGE,
    requested: PERM_HTTP | PERM_SECRETS | PERM_PROVIDERS
);
