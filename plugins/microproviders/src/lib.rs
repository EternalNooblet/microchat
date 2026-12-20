use microchat_sdk::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static CONVERSATION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct ChatSession {
    conversation_id: String,
    history: Vec<ProviderMessage>,
    selected_provider: Option<String>,
    selected_model: Option<String>,
}

#[derive(Clone)]
struct SessionSnapshot {
    conversation_id: String,
    history: Vec<ProviderMessage>,
    selected_provider: Option<String>,
    selected_model: Option<String>,
}

#[derive(Default)]
struct JobsState {
    next_job_id: u64,
    cancels: HashMap<u64, Arc<AtomicBool>>,
    workers: Vec<JoinHandle<()>>,
}

struct SharedState {
    sessions: Mutex<HashMap<u64, ChatSession>>,
    jobs: Mutex<JobsState>,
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

fn get_or_create_session(
    sessions: &mut HashMap<u64, ChatSession>,
    session_id: u64,
) -> &mut ChatSession {
    sessions.entry(session_id).or_insert_with(|| ChatSession {
        conversation_id: new_conversation_id(),
        history: Vec::new(),
        selected_provider: None,
        selected_model: None,
    })
}

fn session_snapshot(sessions: &mut HashMap<u64, ChatSession>, session_id: u64) -> SessionSnapshot {
    let session = get_or_create_session(sessions, session_id);
    SessionSnapshot {
        conversation_id: session.conversation_id.clone(),
        history: session.history.clone(),
        selected_provider: session.selected_provider.clone(),
        selected_model: session.selected_model.clone(),
    }
}

fn replace_session_from_source(
    sessions: &mut HashMap<u64, ChatSession>,
    target_session_id: u64,
    source_session_id: u64,
) -> (Option<String>, Option<String>) {
    let source_selection = sessions
        .get(&source_session_id)
        .map(|session| {
            (
                session.selected_provider.clone(),
                session.selected_model.clone(),
            )
        })
        .unwrap_or((None, None));
    sessions.insert(
        target_session_id,
        ChatSession {
            conversation_id: new_conversation_id(),
            history: Vec::new(),
            selected_provider: source_selection.0.clone(),
            selected_model: source_selection.1.clone(),
        },
    );
    source_selection
}

fn append_exchange(
    shared: &SharedState,
    session_id: u64,
    conversation_id: &str,
    prompt: &str,
    reply: &str,
) {
    let mut sessions = lock_unpoisoned(&shared.sessions);
    if let Some(session) = sessions.get_mut(&session_id) {
        if session.conversation_id == conversation_id {
            session.history.push(ProviderMessage {
                role: "user".into(),
                content: prompt.to_string(),
            });
            session.history.push(ProviderMessage {
                role: "assistant".into(),
                content: reply.to_string(),
            });
        }
    }
}

enum HostCaller {
    Sync {
        host: Host,
        invocation_id: u64,
    },
    Async {
        host: Host,
        cancel: Arc<AtomicBool>,
    },
}

impl HostCaller {
    fn host(&self) -> Host {
        match self {
            HostCaller::Sync { host, .. } | HostCaller::Async { host, .. } => *host,
        }
    }

    fn is_cancelled(&self) -> bool {
        match self {
            HostCaller::Sync {
                host,
                invocation_id,
            } => host.is_cancelled(*invocation_id),
            HostCaller::Async { cancel, .. } => cancel.load(Ordering::SeqCst),
        }
    }

    fn call(&self, capability: u32, payload: &[u8]) -> Result<Vec<u8>, PluginError> {
        match self {
            HostCaller::Sync {
                host,
                invocation_id,
            } => host
                .call_blocking(*invocation_id, capability, payload)
                .map_err(PluginError::from),
            HostCaller::Async { host, cancel } => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(PluginError::cancelled("cancelled"));
                }
                let handle = host
                    .call_start(capability, payload)
                    .map_err(PluginError::from)?;
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        let _ = host.call_cancel(handle);
                        return Err(PluginError::cancelled("cancelled"));
                    }
                    match host.call_poll(handle) {
                        HostPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
                        HostPoll::Ready(bytes) => return Ok(bytes),
                        HostPoll::Error { status, message } => {
                            if status == STATUS_CANCELLED {
                                return Err(PluginError::cancelled(if message.is_empty() {
                                    "host call cancelled".to_string()
                                } else {
                                    message
                                }));
                            }
                            return Err(PluginError::new(status, message));
                        }
                    }
                }
            }
        }
    }

    fn sleep(&self, duration: Duration) -> Result<(), PluginError> {
        let deadline = Instant::now() + duration;
        loop {
            if self.is_cancelled() {
                return Err(PluginError::cancelled("cancelled"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            let remaining = deadline - now;
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }
}

fn host_parts_call(
    caller: &HostCaller,
    capability: u32,
    parts: &[&[u8]],
) -> Result<Vec<u8>, PluginError> {
    let payload = encode_parts(parts);
    caller.call(capability, &payload)
}

fn list_providers(caller: &HostCaller) -> Result<Vec<ProviderHostEntry>, PluginError> {
    let bytes = host_parts_call(caller, HOST_CAP_PROVIDER, &[b"list"])?;
    decode_provider::<Vec<ProviderHostEntry>>(&bytes).map_err(|e| PluginError::error(e.to_string()))
}

fn broker_call(
    caller: &HostCaller,
    identity: &str,
    method: u32,
    payload: &[u8],
) -> Result<Vec<u8>, PluginError> {
    let method_text = method.to_string();
    host_parts_call(
        caller,
        HOST_CAP_PROVIDER,
        &[b"call", identity.as_bytes(), method_text.as_bytes(), payload],
    )
}

fn provider_info(caller: &HostCaller, identity: &str) -> Result<ProviderManifest, PluginError> {
    let bytes = broker_call(caller, identity, METHOD_PROVIDER_INFO, &[])?;
    decode_provider::<ProviderManifest>(&bytes).map_err(|e| PluginError::error(e.to_string()))
}

fn get_secret(caller: &HostCaller, key: &str) -> Result<Option<String>, PluginError> {
    let payload = encode_parts(&[key.as_bytes()]);
    match caller.call(HOST_CAP_SECRETS, &payload) {
        Ok(bytes) => Ok(Some(
            String::from_utf8_lossy(&bytes).trim().to_string(),
        )),
        Err(error) if error.code == STATUS_NOT_FOUND => Ok(None),
        Err(error) => Err(error),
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

fn discover(
    caller: &HostCaller,
    check_secrets: bool,
) -> Result<Vec<ProviderChoice>, PluginError> {
    let entries = list_providers(caller)?;
    let mut choices = Vec::new();
    for entry in entries {
        match provider_info(caller, &entry.identity) {
            Ok(manifest) => {
                let secret_set = if check_secrets {
                    get_secret(caller, &manifest.secret_key)?.is_some()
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
                caller.host().log(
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

fn choose_provider(
    caller: &HostCaller,
    choices: &[ProviderChoice],
    selected_provider: Option<&str>,
) -> Result<ProviderChoice, PluginError> {
    if let Some(selected) = selected_provider {
        let found = choices
            .iter()
            .find(|choice| choice.manifest.id == selected || choice.identity == selected)
            .ok_or_else(|| {
                PluginError::error(format!(
                    "Selected provider '{selected}' is not active. Use /providers."
                ))
            })?;
        return Ok(ProviderChoice {
            identity: found.identity.clone(),
            manifest: found.manifest.clone(),
            secret_set: false,
        });
    }
    for choice in choices {
        if get_secret(caller, &choice.manifest.secret_key)?.is_some() {
            return Ok(ProviderChoice {
                identity: choice.identity.clone(),
                manifest: choice.manifest.clone(),
                secret_set: true,
            });
        }
    }
    Err(PluginError::error(
        "No configured provider API key found. Use /providers and /key <name>.",
    ))
}

struct HttpOutcome {
    bytes: Vec<u8>,
    attempts: u32,
    last_status: u16,
}

fn http_call_with_retries(
    caller: &HostCaller,
    payload: &[u8],
    progress: &mut dyn FnMut(&str),
) -> Result<HttpOutcome, PluginError> {
    let mut retry_index = 0u32;
    let mut attempts = 0u32;
    loop {
        if caller.is_cancelled() {
            return Err(PluginError::cancelled("cancelled"));
        }
        attempts = attempts.saturating_add(1);
        match caller.call(HOST_CAP_HTTP, payload) {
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
                if matches!(status, 429 | 500 | 502 | 503 | 504) && retry_index < 2 {
                    retry_index += 1;
                    progress(&format!("retrying (attempt {retry_index}/3)"));
                    caller.sleep(Duration::from_millis(250 * retry_index as u64))?;
                    continue;
                }
                return Ok(HttpOutcome {
                    bytes,
                    attempts,
                    last_status: status,
                });
            }
            Err(error) => return Err(error),
        }
    }
}

struct ChatSuccess {
    content: String,
    stats: ChatRequestStats,
    provider_identity: String,
}

fn build_chat_stats(
    choice: &ProviderChoice,
    requested_model: String,
    response: &ProviderChatResponse,
    attempts: u32,
    http_status: u16,
    duration_ms: u64,
) -> ChatRequestStats {
    let usage = response.usage.clone().normalized();
    let model = if response.model.trim().is_empty() {
        requested_model.clone()
    } else {
        response.model.clone()
    };
    let tokens_per_second = if duration_ms > 0 {
        usage.completion_tokens as f64 / (duration_ms as f64 / 1000.0)
    } else {
        0.0
    };
    ChatRequestStats {
        provider_id: choice.manifest.id.clone(),
        provider_name: choice.manifest.display_name.clone(),
        requested_model,
        model,
        duration_ms,
        attempts,
        http_status,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
        cached_tokens: usage.cached_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        tokens_per_second,
        finish_reason: response.finish_reason.clone(),
        response_id: response.response_id.clone(),
    }
}

fn execute_chat(
    caller: &HostCaller,
    selected_provider: Option<&str>,
    selected_model: Option<&str>,
    conversation_id: &str,
    history: &[ProviderMessage],
    prompt: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<ChatSuccess, PluginError> {
    progress("resolving provider");
    let choices = discover(caller, false)?;
    if choices.is_empty() {
        return Err(PluginError::error(
            "No active provider plugins. Approve and enable a provider plugin, then use /providers.",
        ));
    }
    let chosen = choose_provider(caller, &choices, selected_provider)?;
    let api_key = get_secret(caller, &chosen.manifest.secret_key)?.ok_or_else(|| {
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

    let requested_model = selected_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| chosen.manifest.default_model.clone());
    progress(&format!(
        "contacting {} ({})",
        chosen.manifest.display_name, requested_model
    ));

    let mut messages = history.to_vec();
    messages.push(ProviderMessage {
        role: "user".into(),
        content: prompt.to_string(),
    });
    let request = ProviderChatRequest {
        model: selected_model.map(str::to_string),
        messages,
        conversation_id: conversation_id.to_string(),
    };
    let request_bytes =
        encode_provider(&request).map_err(|e| PluginError::error(e.to_string()))?;
    let spec_bytes = broker_call(
        caller,
        &chosen.identity,
        METHOD_PROVIDER_BUILD_REQUEST,
        &request_bytes,
    )?;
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
            format!(
                "microchat/{} (provider {})",
                env!("CARGO_PKG_VERSION"),
                chosen.manifest.id
            ),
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
    let started = Instant::now();
    let http = http_call_with_retries(caller, &payload, progress)?;
    let duration_ms = started.elapsed().as_millis() as u64;
    let response_parts = decode_parts(&http.bytes).map_err(|e| {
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
        .unwrap_or(http.last_status);
    let body = String::from_utf8_lossy(&response_parts[2]).into_owned();
    let parse_payload = encode_provider(&ProviderHttpResponse { status, body })
        .map_err(|e| PluginError::error(e.to_string()))?;
    let result_bytes = broker_call(
        caller,
        &chosen.identity,
        METHOD_PROVIDER_PARSE_RESPONSE,
        &parse_payload,
    )?;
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
    let stats = build_chat_stats(
        &chosen,
        requested_model,
        &result,
        http.attempts,
        http.last_status,
        duration_ms,
    );
    Ok(ChatSuccess {
        content: result.content,
        stats,
        provider_identity: chosen.identity,
    })
}

fn emit_chat_event(host: Host, event: &ChatJobEvent) {
    match encode_provider(event) {
        Ok(payload) => {
            let _ = host.notify(HOST_EVENT_CHAT_JOB, &payload);
        }
        Err(error) => host.log(3, format!("failed to encode chat job event: {error}")),
    }
}

fn run_chat_job(
    host: Host,
    shared: Arc<SharedState>,
    job_id: u64,
    session_id: u64,
    message_id: u64,
    prompt: String,
    snapshot: SessionSnapshot,
    cancel: Arc<AtomicBool>,
) {
    struct CancelGuard {
        shared: Arc<SharedState>,
        job_id: u64,
    }

    impl Drop for CancelGuard {
        fn drop(&mut self) {
            let mut jobs = lock_unpoisoned(&self.shared.jobs);
            jobs.cancels.remove(&self.job_id);
        }
    }

    let _guard = CancelGuard {
        shared: shared.clone(),
        job_id,
    };
    let caller = HostCaller::Async {
        host,
        cancel: cancel.clone(),
    };
    let result = {
        let progress_host = host;
        let progress_cancel = cancel.clone();
        let mut progress = move |stage: &str| {
            if progress_cancel.load(Ordering::SeqCst) {
                return;
            }
            let event = ChatJobEvent {
                job_id,
                session_id,
                message_id,
                stage: stage.to_string(),
                done: false,
                ok: false,
                reply: String::new(),
                error: String::new(),
                stats: None,
            };
            emit_chat_event(progress_host, &event);
        };
        execute_chat(
            &caller,
            snapshot.selected_provider.as_deref(),
            snapshot.selected_model.as_deref(),
            &snapshot.conversation_id,
            &snapshot.history,
            &prompt,
            &mut progress,
        )
    };
    let emit_cancelled = || {
        let event = ChatJobEvent {
            job_id,
            session_id,
            message_id,
            stage: String::new(),
            done: true,
            ok: false,
            reply: String::new(),
            error: "request cancelled".to_string(),
            stats: None,
        };
        emit_chat_event(host, &event);
    };
    if cancel.load(Ordering::SeqCst) {
        emit_cancelled();
        return;
    }
    match result {
        Ok(success) => {
            if cancel.load(Ordering::SeqCst) {
                emit_cancelled();
                return;
            }
            append_exchange(
                &shared,
                session_id,
                &snapshot.conversation_id,
                &prompt,
                &success.content,
            );
            host.log(
                1,
                format!(
                    "provider chat completed via {} ({})",
                    success.stats.provider_id, success.provider_identity
                ),
            );
            if cancel.load(Ordering::SeqCst) {
                emit_cancelled();
                return;
            }
            let event = ChatJobEvent {
                job_id,
                session_id,
                message_id,
                stage: String::new(),
                done: true,
                ok: true,
                reply: success.content,
                error: String::new(),
                stats: Some(success.stats),
            };
            emit_chat_event(host, &event);
        }
        Err(error) => {
            if error.code == STATUS_CANCELLED || cancel.load(Ordering::SeqCst) {
                emit_cancelled();
                return;
            }
            let error_text = if error.message.is_empty() {
                status_name(error.code).to_string()
            } else {
                error.message
            };
            let event = ChatJobEvent {
                job_id,
                session_id,
                message_id,
                stage: String::new(),
                done: true,
                ok: false,
                reply: String::new(),
                error: error_text,
                stats: None,
            };
            emit_chat_event(host, &event);
        }
    }
}

struct MicroProviders {
    shared: Arc<SharedState>,
}

impl MicroProviders {
    fn chat(&mut self, ctx: &CallContext<'_>, input: &[u8]) -> Result<Vec<u8>, PluginError> {
        let prompt = String::from_utf8_lossy(input).into_owned();
        let snapshot = {
            let mut sessions = lock_unpoisoned(&self.shared.sessions);
            session_snapshot(&mut sessions, ctx.session_id)
        };
        let caller = HostCaller::Sync {
            host: *ctx.host,
            invocation_id: ctx.invocation_id,
        };
        let mut no_progress = |_stage: &str| {};
        let success = execute_chat(
            &caller,
            snapshot.selected_provider.as_deref(),
            snapshot.selected_model.as_deref(),
            &snapshot.conversation_id,
            &snapshot.history,
            &prompt,
            &mut no_progress,
        )?;
        append_exchange(
            &self.shared,
            ctx.session_id,
            &snapshot.conversation_id,
            &prompt,
            &success.content,
        );
        ctx.host.log(
            1,
            format!(
                "provider chat completed via {} ({})",
                success.stats.provider_id, success.provider_identity
            ),
        );
        Ok(success.content.into_bytes())
    }

    fn start_chat(&mut self, ctx: &CallContext<'_>, input: &[u8]) -> Result<Vec<u8>, PluginError> {
        let prompt = String::from_utf8_lossy(input).into_owned();
        if prompt.trim().is_empty() {
            return Err(PluginError::invalid_argument("message cannot be empty"));
        }
        let snapshot = {
            let mut sessions = lock_unpoisoned(&self.shared.sessions);
            session_snapshot(&mut sessions, ctx.session_id)
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let host = *ctx.host;
        let shared = self.shared.clone();
        let session_id = ctx.session_id;
        let message_id = ctx.message_id;
        let job_id = {
            let mut jobs = lock_unpoisoned(&shared.jobs);
            let mut live_workers = Vec::with_capacity(jobs.workers.len() + 1);
            for handle in jobs.workers.drain(..) {
                if handle.is_finished() {
                    let _ = handle.join();
                } else {
                    live_workers.push(handle);
                }
            }
            jobs.workers = live_workers;
            jobs.next_job_id = jobs.next_job_id.wrapping_add(1).max(1);
            while jobs.cancels.contains_key(&jobs.next_job_id) {
                jobs.next_job_id = jobs.next_job_id.wrapping_add(1).max(1);
            }
            let job_id = jobs.next_job_id;
            jobs.cancels.insert(job_id, cancel.clone());
            let worker_shared = shared.clone();
            let worker_cancel = cancel.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("microchat-chat-job-{job_id}"))
                .spawn(move || {
                    run_chat_job(
                        host,
                        worker_shared,
                        job_id,
                        session_id,
                        message_id,
                        prompt,
                        snapshot,
                        worker_cancel,
                    );
                });
            match spawned {
                Ok(handle) => {
                    jobs.workers.push(handle);
                }
                Err(error) => {
                    jobs.cancels.remove(&job_id);
                    return Err(PluginError::error(format!(
                        "failed to start chat worker: {error}"
                    )));
                }
            }
            job_id
        };
        Ok(job_id.to_string().into_bytes())
    }

    fn control(&mut self, ctx: &CallContext<'_>, input: &[u8]) -> Result<Vec<u8>, PluginError> {
        let text = String::from_utf8_lossy(input).trim().to_string();
        let mut parts = text.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or_default();
        let argument = parts.next().map(str::trim).filter(|arg| !arg.is_empty());
        let (selected_provider, selected_model) = {
            let mut sessions = lock_unpoisoned(&self.shared.sessions);
            let session = get_or_create_session(&mut sessions, ctx.session_id);
            (
                session.selected_provider.clone(),
                session.selected_model.clone(),
            )
        };
        let caller = HostCaller::Sync {
            host: *ctx.host,
            invocation_id: ctx.invocation_id,
        };
        match command {
            "providers" | "list" => {
                let choices = discover(&caller, true)?;
                let current_id = selected_provider.as_ref().cloned().or_else(|| {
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
                    if let Some(model) = &selected_model {
                        lines.push(format!("model override: {model}"));
                    }
                }
                Ok(lines.join("\n").into_bytes())
            }
            "provider" => {
                let Some(target) = argument else {
                    return Err(PluginError::invalid_argument("usage: /provider <id>"));
                };
                let choices = discover(&caller, false)?;
                let Some(choice) = choices
                    .iter()
                    .find(|choice| choice.manifest.id == target || choice.identity == target)
                else {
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
                {
                    let mut sessions = lock_unpoisoned(&self.shared.sessions);
                    let session = get_or_create_session(&mut sessions, ctx.session_id);
                    session.selected_provider = Some(choice.manifest.id.clone());
                    session.selected_model = None;
                }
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
                let provider = {
                    let mut sessions = lock_unpoisoned(&self.shared.sessions);
                    let session = get_or_create_session(&mut sessions, ctx.session_id);
                    session.selected_model = Some(model.to_string());
                    session.selected_provider.clone()
                }
                .unwrap_or_else(|| "auto".to_string());
                Ok(format!("Selected model: {model} (provider: {provider})").into_bytes())
            }
            "new" => {
                let Some(source_arg) = argument else {
                    return Err(PluginError::invalid_argument(
                        "usage: /new <source_session_id>",
                    ));
                };
                let source_session_id: u64 = source_arg.parse().map_err(|_| {
                    PluginError::invalid_argument("source session id must be a number")
                })?;
                let (inherited_provider, inherited_model) = {
                    let mut sessions = lock_unpoisoned(&self.shared.sessions);
                    replace_session_from_source(
                        &mut sessions,
                        ctx.session_id,
                        source_session_id,
                    )
                };
                let provider_text = inherited_provider.as_deref().unwrap_or("auto");
                let model_text = inherited_model.as_deref().unwrap_or("default");
                Ok(format!(
                    "Started new conversation (provider: {provider_text}, model: {model_text})."
                )
                .into_bytes())
            }
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "unsupported provider control command",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        let workers = {
            let mut jobs = lock_unpoisoned(&self.shared.jobs);
            for cancel in jobs.cancels.values() {
                cancel.store(true, Ordering::SeqCst);
            }
            std::mem::take(&mut jobs.workers)
        };
        for worker in workers {
            let _ = worker.join();
        }
        {
            let mut jobs = lock_unpoisoned(&self.shared.jobs);
            jobs.cancels.clear();
        }
        host.log(1, "microproviders shutdown");
    }
}

impl Plugin for MicroProvidersPlugin {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "microproviders initialized");
        Ok(Self {
            inner: MicroProviders {
                shared: Arc::new(SharedState {
                    sessions: Mutex::new(HashMap::new()),
                    jobs: Mutex::new(JobsState::default()),
                }),
            },
        })
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_CHAT_MESSAGE, METHOD_CHAT_SEND) => self.inner.chat(ctx, ctx.input),
            (CAP_CHAT_MESSAGE, METHOD_CHAT_START) => self.inner.start_chat(ctx, ctx.input),
            (CAP_CHAT_MESSAGE, METHOD_CHAT_CONTROL) => self.inner.control(ctx, ctx.input),
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "microproviders supports chat.message methods send, start, and control",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        self.inner.shutdown(host);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn session(provider: Option<&str>, model: Option<&str>, history: Vec<ProviderMessage>) -> ChatSession {
        ChatSession {
            conversation_id: "ses_original".into(),
            history,
            selected_provider: provider.map(str::to_string),
            selected_model: model.map(str::to_string),
        }
    }

    #[test]
    fn new_conversation_inherits_provider_and_model_selection() {
        let mut sessions = HashMap::new();
        sessions.insert(
            1,
            session(
                Some("opencode-go"),
                Some("deepseek-v4-pro"),
                vec![ProviderMessage {
                    role: "user".into(),
                    content: "old".into(),
                }],
            ),
        );
        sessions.insert(2, session(Some("other"), Some("old-model"), Vec::new()));

        let inherited = replace_session_from_source(&mut sessions, 2, 1);
        assert_eq!(inherited.0.as_deref(), Some("opencode-go"));
        assert_eq!(inherited.1.as_deref(), Some("deepseek-v4-pro"));

        let target = sessions.get(&2).unwrap();
        assert_eq!(target.selected_provider.as_deref(), Some("opencode-go"));
        assert_eq!(target.selected_model.as_deref(), Some("deepseek-v4-pro"));
        assert!(target.history.is_empty());
        assert_ne!(target.conversation_id, "ses_original");
        let source = sessions.get(&1).unwrap();
        assert_eq!(source.conversation_id, "ses_original");
        assert_eq!(source.history.len(), 1);
    }

    #[test]
    fn new_conversation_with_missing_source_uses_auto_selection() {
        let mut sessions = HashMap::new();
        sessions.insert(3, session(Some("opencode-go"), Some("custom"), Vec::new()));

        let inherited = replace_session_from_source(&mut sessions, 3, 99);
        assert_eq!(inherited, (None, None));
        let target = sessions.get(&3).unwrap();
        assert_eq!(target.selected_provider, None);
        assert_eq!(target.selected_model, None);
        assert!(target.history.is_empty());
        assert_ne!(target.conversation_id, "ses_original");
    }

    #[test]
    fn chat_stats_normalize_usage_and_fallback_to_requested_model() {
        let choice = ProviderChoice {
            identity: "plugin.opencode".into(),
            manifest: ProviderManifest {
                id: "opencode-go".into(),
                display_name: "OpenCode Go".into(),
                description: String::new(),
                secret_key: "opencode-go".into(),
                default_model: "default-model".into(),
                models: Vec::new(),
            },
            secret_set: true,
        };
        let response = ProviderChatResponse {
            ok: true,
            content: "hi".into(),
            error: String::new(),
            model: String::new(),
            finish_reason: "stop".into(),
            response_id: "resp-123".into(),
            usage: ProviderUsage {
                prompt_tokens: 100,
                completion_tokens: 20,
                total_tokens: 0,
                cached_tokens: 40,
                reasoning_tokens: 5,
            },
        };
        let stats = build_chat_stats(
            &choice,
            "default-model".into(),
            &response,
            2,
            200,
            500,
        );
        assert_eq!(stats.provider_id, "opencode-go");
        assert_eq!(stats.provider_name, "OpenCode Go");
        assert_eq!(stats.requested_model, "default-model");
        assert_eq!(stats.model, "default-model");
        assert_eq!(stats.duration_ms, 500);
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.http_status, 200);
        assert_eq!(stats.prompt_tokens, 100);
        assert_eq!(stats.completion_tokens, 20);
        assert_eq!(stats.total_tokens, 120);
        assert_eq!(stats.cached_tokens, 40);
        assert_eq!(stats.reasoning_tokens, 5);
        assert_eq!(stats.finish_reason, "stop");
        assert_eq!(stats.response_id, "resp-123");
        assert!((stats.tokens_per_second - 40.0).abs() < f64::EPSILON);

        let response_model = ProviderChatResponse {
            model: "returned-model".into(),
            ..response
        };
        let stats = build_chat_stats(
            &choice,
            "requested-model".into(),
            &response_model,
            1,
            200,
            0,
        );
        assert_eq!(stats.model, "returned-model");
        assert_eq!(stats.tokens_per_second, 0.0);
    }
}
