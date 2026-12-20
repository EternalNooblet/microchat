use microchat_api::{
    decode_parts, encode_parts, CAP_CHAT_MESSAGE, CAP_LLM_PROVIDER, HOST_CAP_HTTP,
    HOST_CAP_SECRETS, METHOD_CHAT_CONTROL, PERM_HTTP, PERM_PROVIDERS, PERM_SECRETS,
    STATUS_PERMISSION_DENIED,
};
use microchat_host::shell::ShellSession;
use microchat_host::{
    HostRuntime, Manager, ManagerConfig, RuntimeError, RuntimeRequest,
};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn lib_file(name: &str) -> String {
    format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        name,
        std::env::consts::DLL_SUFFIX
    )
}

fn build_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = workspace_root();
        let debug_dir = root.join("target/debug");
        let required = [
            "microchat_microproviders",
            "microchat_provider_opencode_go",
            "microchat_provider_commandcode_goat",
            "fixture_provider_denied",
        ];
        if required
            .iter()
            .all(|name| debug_dir.join(lib_file(name)).is_file())
        {
            return debug_dir;
        }
        let build_target = root.join("target/test-provider-build");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let mut cmd = Command::new(cargo);
        cmd.arg("build")
            .arg("--offline")
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&build_target);
        for package in [
            "microchat-plugin-microproviders",
            "microchat-plugin-provider-opencode-go",
            "microchat-plugin-provider-commandcode-goat",
            "fixture-provider-denied",
        ] {
            cmd.arg("-p").arg(package);
        }
        let status = cmd.status().expect("build provider test plugins");
        assert!(status.success(), "building provider test plugins failed");
        build_target.join("debug")
    })
}

fn lib_path(name: &str) -> PathBuf {
    build_dir().join(lib_file(name))
}

struct TestEnv {
    root: PathBuf,
    plugins: PathBuf,
    data: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = workspace_root()
            .join("target/test-work")
            .join(format!("providers-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let plugins = root.join("plugins");
        let data = root.join("data");
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&data).unwrap();
        Self {
            root,
            plugins,
            data,
        }
    }

    fn install(&self, lib_name: &str, dest_stem: &str) -> PathBuf {
        let src = lib_path(lib_name);
        let file_name = format!("{dest_stem}{}", std::env::consts::DLL_SUFFIX);
        let dst = self.plugins.join(&file_name);
        let tmp = self.plugins.join(format!(".{file_name}.tmp"));
        fs::copy(&src, &tmp).unwrap();
        fs::rename(&tmp, &dst).unwrap();
        dst
    }

    fn manager(&self, runtime: Arc<dyn HostRuntime>) -> Arc<Manager> {
        let config = ManagerConfig::new(&self.plugins, &self.data)
            .with_runtime(runtime)
            .with_stable_interval(Duration::ZERO)
            .with_stability_attempts(1);
        Arc::new(Manager::new(config).expect("manager"))
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn hash_for(manager: &Manager, identity: &str) -> String {
    manager
        .plugin_files()
        .into_iter()
        .find(|file| file.identity == identity)
        .unwrap_or_else(|| panic!("plugin {identity} not discovered"))
        .hash
}

fn accept(manager: &Manager, identity: &str) -> String {
    let hash = hash_for(manager, identity);
    manager.accept_hash(&hash).unwrap();
    hash
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    url: String,
    headers: String,
    body: String,
}

#[derive(Default)]
struct MockInner {
    requests: Mutex<Vec<RecordedRequest>>,
    retry_once: AtomicBool,
    delay_ms: AtomicU64,
    active_http: AtomicU64,
    max_http: AtomicU64,
}

#[derive(Clone, Default)]
struct MockRuntime {
    inner: Arc<MockInner>,
}

impl MockRuntime {
    fn requests(&self) -> Vec<RecordedRequest> {
        self.inner.requests.lock().unwrap().clone()
    }

    fn retry_next_request(&self) {
        self.inner.retry_once.store(true, Ordering::SeqCst);
    }

    fn set_delay_ms(&self, delay_ms: u64) {
        self.inner.delay_ms.store(delay_ms, Ordering::SeqCst);
    }

    fn max_concurrent_http(&self) -> u64 {
        self.inner.max_http.load(Ordering::SeqCst)
    }
}

fn read_secret_file(data_dir: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(data_dir.join("secrets")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            if name.trim() == key {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

impl HostRuntime for MockRuntime {
    fn call(&self, request: RuntimeRequest<'_>) -> Result<Vec<u8>, RuntimeError> {
        match request.capability {
            HOST_CAP_HTTP => {
                let parts = decode_parts(request.payload)
                    .map_err(|e| RuntimeError::InvalidArgument(e.to_string()))?;
                let delay = self.inner.delay_ms.load(Ordering::SeqCst);
                let active = self.inner.active_http.fetch_add(1, Ordering::SeqCst) + 1;
                self.inner.max_http.fetch_max(active, Ordering::SeqCst);
                if delay > 0 {
                    std::thread::sleep(Duration::from_millis(delay));
                }
                self.inner.active_http.fetch_sub(1, Ordering::SeqCst);
                if parts.len() != 4 {
                    return Err(RuntimeError::InvalidArgument(
                        "mock HTTP expects structured [method, url, headers, body]".into(),
                    ));
                }
                let method = String::from_utf8_lossy(&parts[0]).into_owned();
                let url = String::from_utf8_lossy(&parts[1]).into_owned();
                let headers = String::from_utf8_lossy(&parts[2]).into_owned();
                let body = String::from_utf8_lossy(&parts[3]).into_owned();
                self.inner.requests.lock().unwrap().push(RecordedRequest {
                    method,
                    url: url.clone(),
                    headers: headers.clone(),
                    body: body.clone(),
                });
                let mut status = 200u16;
                let response_body = if self
                    .inner
                    .retry_once
                    .swap(false, Ordering::SeqCst)
                    && body.contains("retry-trigger")
                {
                    status = 429;
                    json!({
                        "error": {
                            "message": "rate limited",
                            "type": "rate_limit_error"
                        }
                    })
                    .to_string()
                } else if url.contains("opencode.ai/inference/go/openai/v1/chat/completions") {
                    json!({
                        "model": "deepseek-v4.1-flash",
                        "choices": [{
                            "message": {"role": "assistant", "content": "opencode reply"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}
                    })
                    .to_string()
                } else if url.contains("api.commandcode.ai/provider/v1/chat/completions") {
                    json!({
                        "model": "deepseek/deepseek-v4.1-flash",
                        "choices": [{
                            "message": {"role": "assistant", "content": "commandcode reply"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}
                    })
                    .to_string()
                } else {
                    return Err(RuntimeError::NotFound(format!("unexpected mock URL {url}")));
                };
                Ok(encode_parts(&[
                    status.to_string().as_bytes(),
                    b"content-type: application/json\n",
                    response_body.as_bytes(),
                ]))
            }
            HOST_CAP_SECRETS => {
                let parts = decode_parts(request.payload)
                    .map_err(|e| RuntimeError::InvalidArgument(e.to_string()))?;
                let key = String::from_utf8_lossy(&parts[0]).into_owned();
                read_secret_file(request.data_dir, &key)
                    .map(|value| value.into_bytes())
                    .ok_or_else(|| RuntimeError::NotFound(format!("secret '{key}' not found")))
            }
            other => Err(RuntimeError::Unsupported(format!(
                "mock runtime does not support capability {other}"
            ))),
        }
    }
}

fn set_key(shell: &mut ShellSession, key: &str, secret: &str) {
    let response = shell.submit_line(&format!("/key {key}"));
    assert!(response.messages[0].text.contains("input hidden"));
    let response = shell.submit_line(secret);
    assert_eq!(
        response.messages[0].text,
        format!("Saved API key for {key}.")
    );
    assert!(!shell
        .transcript()
        .iter()
        .any(|entry| entry.text.contains(secret)));
}

fn chat(manager: &Manager, session_id: u64, text: &str) -> Result<String, String> {
    let results = manager.send_session_message(session_id, text).unwrap();
    assert_eq!(results.len(), 1, "expected microproviders as sole chat plugin");
    assert_eq!(results[0].plugin, "microchat.microproviders");
    match &results[0].result {
        Ok(bytes) => Ok(String::from_utf8_lossy(bytes).into_owned()),
        Err(error) => Err(error.to_string()),
    }
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (header_name, value) = line.split_once(':')?;
        if header_name.trim().eq_ignore_ascii_case(name) {
            Some(value.trim().to_string())
        } else {
            None
        }
    })
}

fn control(manager: &Manager, session_id: u64, payload: &str) -> String {
    let results = manager.route_capability_with_context(
        CAP_CHAT_MESSAGE,
        METHOD_CHAT_CONTROL,
        payload.as_bytes(),
        session_id,
        0,
    );
    assert_eq!(results.len(), 1);
    let bytes = results[0].result.as_ref().expect("control result");
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn providers_are_inert_until_microproviders_and_keys_are_ready() {
    let env = TestEnv::new("flow");
    let mock = MockRuntime::default();
    env.install("microchat_microproviders", "microproviders");
    env.install("microchat_provider_opencode_go", "provider-opencode-go");
    env.install("microchat_provider_commandcode_goat", "provider-commandcode-goat");
    let manager = env.manager(Arc::new(mock.clone()));
    manager.scan().unwrap();

    let files = manager.plugin_files();
    let micro = files
        .iter()
        .find(|file| file.identity == "microchat.microproviders")
        .unwrap();
    assert_eq!(micro.provided, CAP_CHAT_MESSAGE);
    assert_eq!(micro.requested, PERM_HTTP | PERM_SECRETS | PERM_PROVIDERS);
    let provider = files
        .iter()
        .find(|file| file.identity == "microchat.providers.opencode-go")
        .unwrap();
    assert_eq!(provider.provided, CAP_LLM_PROVIDER);
    assert_eq!(provider.requested, 0);

    // Approving only a provider plugin loads it, but it does nothing without
    // microproviders.
    accept(&manager, "microchat.providers.opencode-go");
    assert!(manager
        .active_plugins()
        .iter()
        .any(|plugin| plugin.identity == "microchat.providers.opencode-go"));
    assert!(manager.chat_send("hello").is_empty());
    assert!(mock.requests().is_empty());

    // Approve microproviders and set keys through the host shell/TUI flow.
    // The pending provider must be resolved (denied for now) so the shell
    // shows no consent card while testing commands.
    accept(&manager, "microchat.microproviders");
    manager
        .deny_hash(&hash_for(&manager, "microchat.providers.commandcode-goat"))
        .unwrap();
    let mut shell = ShellSession::new(manager.clone());
    let session_id = shell.ui_snapshot().session_id;
    set_key(&mut shell, "opencode-go", "synthetic-opencode-key");
    set_key(&mut shell, "commandcode-goat", "synthetic-commandcode-key");

    // An unapproved provider is neither listed nor called.
    let providers = control(&manager, session_id, "providers");
    assert!(providers.contains("opencode-go"));
    assert!(providers.contains("key: set"));
    assert!(!providers.contains("commandcode-goat"));
    let response = shell.submit_line("/providers");
    let text = response
        .messages
        .iter()
        .map(|entry| entry.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("opencode-go"));
    assert!(!text.contains("synthetic-opencode-key"));

    // First chat uses the only active provider with a key.
    assert_eq!(
        chat(&manager, session_id, "hello").unwrap(),
        "opencode reply"
    );
    let request = mock.requests().pop().unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.url,
        "https://opencode.ai/inference/go/openai/v1/chat/completions"
    );
    assert_eq!(
        header_value(&request.headers, "authorization").as_deref(),
        Some("Bearer synthetic-opencode-key")
    );
    let session_header = header_value(&request.headers, "x-opencode-session").unwrap();
    assert!(session_header.starts_with("ses_"));
    let user_agent = header_value(&request.headers, "user-agent").unwrap();
    assert!(user_agent.starts_with("microchat/"));
    assert!(user_agent.contains("opencode-go"));
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["model"], "deepseek-v4.1-flash");
    assert_eq!(body["stream"], false);
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"], "hello");

    // Now approve the second provider and explicitly select it; selection is
    // per-session.
    accept(&manager, "microchat.providers.commandcode-goat");
    let providers = control(&manager, session_id, "providers");
    assert!(providers.contains("commandcode-goat"));
    assert!(providers.contains("opencode-go"));
    control(&manager, session_id, "provider commandcode-goat");
    assert_eq!(
        chat(&manager, session_id, "hello again").unwrap(),
        "commandcode reply"
    );
    let request = mock.requests().pop().unwrap();
    assert_eq!(
        request.url,
        "https://api.commandcode.ai/provider/v1/chat/completions"
    );
    assert_eq!(
        header_value(&request.headers, "authorization").as_deref(),
        Some("Bearer synthetic-commandcode-key")
    );
    let command_session = header_value(&request.headers, "commandcode-session-id").unwrap();
    assert_eq!(command_session, session_header);
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["model"], "deepseek/deepseek-v4.1-flash");
    assert_eq!(body["stream"], false);

    // Explicit provider selection switches back without restarting plugins.
    let selected = control(&manager, session_id, "provider opencode-go");
    assert!(selected.contains("Selected provider: OpenCode Go"));
    let response = shell.submit_line("/provider opencode-go");
    assert!(response.messages[0].text.contains("Selected provider"));

    // A fresh session keeps stable session headers and full conversation
    // history across messages.
    let history_session = manager.create_session("history");
    control(&manager, history_session, "provider opencode-go");
    assert_eq!(
        chat(&manager, history_session, "first message").unwrap(),
        "opencode reply"
    );
    let first = mock.requests().pop().unwrap();
    let history_session_header = header_value(&first.headers, "x-opencode-session").unwrap();
    assert_ne!(history_session_header, session_header);
    let first_body: Value = serde_json::from_str(&first.body).unwrap();
    assert_eq!(first_body["messages"].as_array().unwrap().len(), 1);

    assert_eq!(
        chat(&manager, history_session, "second message").unwrap(),
        "opencode reply"
    );
    let second = mock.requests().pop().unwrap();
    assert_eq!(
        header_value(&second.headers, "x-opencode-session").as_deref(),
        Some(history_session_header.as_str())
    );
    let second_body: Value = serde_json::from_str(&second.body).unwrap();
    let messages = second_body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "first message");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "opencode reply");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"], "second message");

    // Model override is per-session and reaches the provider.
    let selected = control(&manager, history_session, "model deepseek-v4-pro");
    assert!(selected.contains("Selected model: deepseek-v4-pro"));
    assert_eq!(
        chat(&manager, history_session, "third message").unwrap(),
        "opencode reply"
    );
    let third = mock.requests().pop().unwrap();
    let third_body: Value = serde_json::from_str(&third.body).unwrap();
    assert_eq!(third_body["model"], "deepseek-v4-pro");

    // Transient 429 is retried once by the common provider layer.
    mock.retry_next_request();
    assert_eq!(
        chat(&manager, history_session, "retry-trigger").unwrap(),
        "opencode reply"
    );
    let retry_requests: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|request| request.body.contains("retry-trigger"))
        .collect();
    assert_eq!(retry_requests.len(), 2);

    // Disabling a selected provider is reported and does not call it.
    manager
        .disable_identity("microchat.providers.opencode-go")
        .unwrap();
    let providers = control(&manager, history_session, "providers");
    assert!(!providers.contains("opencode-go"));
    assert!(providers.contains("commandcode-goat"));
    let before = mock.requests().len();
    let error = chat(&manager, history_session, "after disable").unwrap_err();
    assert!(error.contains("not active"));
    assert_eq!(mock.requests().len(), before);

    // Select the remaining provider, then disable microproviders: provider
    // plugins remain approved/active but become inert.
    control(&manager, history_session, "provider commandcode-goat");
    assert_eq!(
        chat(&manager, history_session, "via commandcode").unwrap(),
        "commandcode reply"
    );
    manager
        .disable_identity("microchat.microproviders")
        .unwrap();
    assert!(manager
        .active_plugins()
        .iter()
        .any(|plugin| plugin.identity == "microchat.providers.commandcode-goat"));
    let before = mock.requests().len();
    assert!(manager.chat_send("inert without microproviders").is_empty());
    assert_eq!(mock.requests().len(), before);
    let _ = env;
}

#[test]
fn missing_key_is_reported_and_control_fallback_without_microproviders() {
    let env = TestEnv::new("missing-key");
    let mock = MockRuntime::default();
    env.install("microchat_microproviders", "microproviders");
    env.install("microchat_provider_opencode_go", "provider-opencode-go");
    let manager = env.manager(Arc::new(mock.clone()));
    manager.scan().unwrap();
    accept(&manager, "microchat.providers.opencode-go");
    accept(&manager, "microchat.microproviders");
    let session = manager.create_session("no-key");
    let error = chat(&manager, session, "hello").unwrap_err();
    assert!(error.contains("No configured provider API key found"));
    assert!(error.contains("/providers"));
    assert!(error.contains("/key"));
    assert!(mock.requests().is_empty());

    let providers = control(&manager, session, "providers");
    assert!(providers.contains("key: missing"));

    control(&manager, session, "provider opencode-go");
    let error = chat(&manager, session, "hello again").unwrap_err();
    assert!(error.contains("API key for OpenCode Go is not set"));
    assert!(error.contains("/key opencode-go"));

    manager
        .disable_identity("microchat.microproviders")
        .unwrap();
    let mut shell = ShellSession::new(manager.clone());
    let response = shell.submit_line("/providers");
    assert!(response.messages[0]
        .text
        .contains("No chat plugin handled provider control"));
    let _ = env;
}

#[test]
fn keys_command_lists_provider_keys_and_opens_picker() {
    let env = TestEnv::new("key-picker");
    let mock = MockRuntime::default();
    env.install("microchat_provider_opencode_go", "provider-opencode-go");
    env.install("microchat_provider_commandcode_goat", "provider-commandcode-goat");
    let manager = env.manager(Arc::new(mock));
    manager.scan().unwrap();
    accept(&manager, "microchat.providers.opencode-go");
    accept(&manager, "microchat.providers.commandcode-goat");
    let mut shell = ShellSession::new(manager.clone());

    let response = shell.submit_line("/keys");
    let text = response
        .messages
        .iter()
        .map(|entry| entry.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("opencode-go"));
    assert!(text.contains("OpenCode Go"));
    assert!(text.contains("missing"));
    assert!(text.contains("commandcode-goat"));
    assert!(text.contains("CommandCode GOAT"));
    let snapshot = shell.ui_snapshot();
    assert!(snapshot.key_picker_open);
    assert_eq!(snapshot.provider_keys.len(), 2);
    assert!(snapshot.provider_keys.iter().all(|key| !key.configured));

    // Selecting a choice submits `/key <name>`, which opens hidden input.
    let chosen = snapshot
        .provider_keys
        .iter()
        .find(|key| key.key == "opencode-go")
        .unwrap();
    let response = shell.submit_line(&format!("/key {}", chosen.key));
    assert!(response.messages[0].text.contains("input hidden"));
    assert!(!shell.key_picker_open());
    let response = shell.submit_line("synthetic-opencode-key");
    assert_eq!(response.messages[0].text, "Saved API key for opencode-go.");

    let snapshot = shell.ui_snapshot();
    let opencode = snapshot
        .provider_keys
        .iter()
        .find(|key| key.key == "opencode-go")
        .unwrap();
    assert!(opencode.configured);
    let commandcode = snapshot
        .provider_keys
        .iter()
        .find(|key| key.key == "commandcode-goat")
        .unwrap();
    assert!(!commandcode.configured);

    // A provider id resolves to its secret key name.
    let response = shell.submit_line("/key commandcode-goat");
    assert!(response.messages[0].text.contains("commandcode-goat"));
    let response = shell.submit_line("");
    assert!(response.messages[0].text.contains("Cancelled"));

    // Stored keys that are not tied to an active provider remain visible and
    // can be changed; key values are never printed.
    let response = shell.submit_line("/key custom-key");
    assert!(response.messages[0].text.contains("input hidden"));
    let response = shell.submit_line("synthetic-custom-value");
    assert!(response.messages[0].text.contains("Saved API key for custom-key."));
    let response = shell.submit_line("/keys");
    let text = response
        .messages
        .iter()
        .map(|entry| entry.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("custom-key"));
    assert!(text.contains("set"));
    assert!(!text.contains("synthetic-opencode-key"));
    assert!(!text.contains("synthetic-custom-value"));
    let _ = env;
}

#[test]
fn provider_broker_denies_plugins_without_the_permission() {
    let env = TestEnv::new("denied");
    let mock = MockRuntime::default();
    env.install("fixture_provider_denied", "provider-denied");
    let manager = env.manager(Arc::new(mock));
    manager.scan().unwrap();
    accept(&manager, "microchat.fixture.provider-denied");
    let results = manager.chat_send("call broker");
    assert_eq!(results.len(), 1);
    let error = results[0].result.as_ref().unwrap_err();
    assert_eq!(error.status, STATUS_PERMISSION_DENIED);
    assert!(error.message.contains("provider permission"));
    let _ = env;
}

fn pump_until_all_idle(shell: &mut ShellSession) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = shell.pump_events();
        let snapshot = shell.ui_snapshot();
        if !snapshot.tabs.iter().any(|tab| tab.busy) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for async chat jobs"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn shell_async_prompt_new_tab_inherits_provider_model_and_shows_stats() {
    let env = TestEnv::new("async-shell");
    let mock = MockRuntime::default();
    env.install("microchat_microproviders", "microproviders");
    env.install("microchat_provider_opencode_go", "provider-opencode-go");
    let manager = env.manager(Arc::new(mock.clone()));
    manager.scan().unwrap();
    accept(&manager, "microchat.providers.opencode-go");
    accept(&manager, "microchat.microproviders");
    let mut shell = ShellSession::new(manager.clone());
    let first_session = shell.ui_snapshot().session_id;
    set_key(&mut shell, "opencode-go", "synthetic-opencode-key");
    let response = shell.submit_line("/provider opencode-go");
    assert!(response.messages[0].text.contains("Selected provider"));
    let response = shell.submit_line("/model deepseek-v4-pro");
    assert!(response.messages[0].text.contains("Selected model"));

    let response = shell.submit_line("hello async");
    assert!(response.messages.is_empty());
    assert!(shell.is_active_busy());
    let snapshot = shell.ui_snapshot();
    assert!(snapshot.tabs[0].busy);
    assert!(snapshot.activity.is_some());
    assert!(snapshot
        .transcript
        .iter()
        .any(|entry| entry.text == "> hello async"));
    // Progress and completion arrive as events, never a blocking send.
    pump_until_all_idle(&mut shell);
    let snapshot = shell.ui_snapshot();
    assert!(!snapshot.tabs[0].busy);
    assert!(snapshot.activity.is_none());
    assert!(snapshot
        .transcript
        .iter()
        .any(|entry| entry.text.contains("opencode reply")));
    let stats = snapshot
        .transcript
        .iter()
        .find(|entry| entry.text.contains("10 in / 2 out / 12 tok"))
        .expect("stats line");
    assert!(stats.text.contains("opencode-go"));
    assert!(stats.text.contains("stop"));
    let request = mock.requests().pop().unwrap();
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["model"], "deepseek-v4-pro");

    // /new creates a tab that inherits the current provider/model, and chat
    // history/transcript stay isolated per tab.
    let response = shell.submit_line("/new");
    assert!(response.messages[0].text.contains("Session 2"));
    let snapshot = shell.ui_snapshot();
    assert_eq!(snapshot.tabs.len(), 2);
    assert!(snapshot.tabs[1].active);
    assert_ne!(snapshot.session_id, first_session);
    shell.submit_line("second tab prompt");
    pump_until_all_idle(&mut shell);
    let request = mock.requests().pop().unwrap();
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["model"], "deepseek-v4-pro");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["content"], "second tab prompt");
    let snapshot = shell.ui_snapshot();
    assert!(snapshot
        .transcript
        .iter()
        .any(|entry| entry.text.contains("10 in / 2 out / 12 tok")));
    assert!(!snapshot.transcript.iter().any(|entry| entry.text.contains("hello async")));
    assert!(shell.activate_tab(first_session));
    let first = shell.ui_snapshot();
    assert!(first.transcript.iter().any(|entry| entry.text == "> hello async"));
    assert!(!first.transcript.iter().any(|entry| entry.text.contains("second tab prompt")));
    let _ = env;
}

#[test]
fn tabs_run_async_prompts_concurrently_without_blocking_each_other() {
    let env = TestEnv::new("async-concurrent");
    let mock = MockRuntime::default();
    env.install("microchat_microproviders", "microproviders");
    env.install("microchat_provider_opencode_go", "provider-opencode-go");
    let manager = env.manager(Arc::new(mock.clone()));
    manager.scan().unwrap();
    accept(&manager, "microchat.providers.opencode-go");
    accept(&manager, "microchat.microproviders");
    let mut shell = ShellSession::new(manager.clone());
    set_key(&mut shell, "opencode-go", "synthetic-opencode-key");
    shell.submit_line("/provider opencode-go");
    mock.set_delay_ms(150);

    shell.submit_line("first tab prompt");
    assert!(shell.ui_snapshot().tabs[0].busy);
    // A control command and another tab's prompt must not wait for the first
    // HTTP request to finish.
    let response = shell.submit_line("/new");
    assert!(response.messages[0].text.contains("Session 2"));
    shell.submit_line("second tab prompt");
    let snapshot = shell.ui_snapshot();
    assert_eq!(snapshot.tabs.len(), 2);
    assert!(snapshot.tabs.iter().all(|tab| tab.busy));
    pump_until_all_idle(&mut shell);
    assert_eq!(mock.max_concurrent_http(), 2);
    assert_eq!(mock.requests().len(), 2);
    let snapshot = shell.ui_snapshot();
    assert!(snapshot.transcript.iter().any(|entry| entry.text.contains("opencode reply")));
    assert!(snapshot
        .transcript
        .iter()
        .any(|entry| entry.text.contains("tok")));
    let _ = env;
}
