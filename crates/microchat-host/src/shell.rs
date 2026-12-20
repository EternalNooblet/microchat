//! Host-owned shell logic shared by the plain prompt and full-screen UI
//! plugins. The host executes commands, consent decisions, chat routing, and
//! plugin management; UI plugins only render [`UiSnapshot`] values and return
//! [`UiAction`] requests.

use microchat_api::{
    decode_provider, format_bits, ChatJobEvent, ChatRequestStats, UiActivePluginInfo,
    UiCommandInfo, UiConsentCard, UiDecision, UiFileInfo, UiInvalidFileInfo, UiLogInfo,
    UiProviderKeyInfo, UiSecretPrompt, UiSnapshot, UiTabInfo, UiTranscriptEntry,
    UiTranscriptKind, CAP_CHAT_MESSAGE, CAP_UI_SHELL, HOST_EVENT_CHAT_JOB, METHOD_CHAT_CONTROL,
    STATUS_UNSUPPORTED,
};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use crate::state::{read_secret_keys, valid_secret_key, write_secret};
use crate::{
    ConsentStatus, DeleteOutcome, FsEvent, Manager, PluginFileView, SourceStatus,
};

pub struct CommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
}

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/help",
        args: "",
        description: "show this help",
    },
    CommandSpec {
        name: "/plugins",
        args: "",
        description: "show plugin files and status",
    },
    CommandSpec {
        name: "/scan",
        args: "",
        description: "rescan the plugins directory",
    },
    CommandSpec {
        name: "/providers",
        args: "",
        description: "list LLM providers and key status",
    },
    CommandSpec {
        name: "/provider",
        args: "<id>",
        description: "select LLM provider",
    },
    CommandSpec {
        name: "/model",
        args: "<id>",
        description: "select LLM model",
    },
    CommandSpec {
        name: "/key",
        args: "<name>",
        description: "set an API key with hidden input",
    },
    CommandSpec {
        name: "/keys",
        args: "",
        description: "list configured API key names",
    },
    CommandSpec {
        name: "/accept",
        args: "<name|hash>",
        description: "approve a plugin file",
    },
    CommandSpec {
        name: "/deny",
        args: "<name|hash>",
        description: "deny a plugin file",
    },
    CommandSpec {
        name: "/enable",
        args: "<name>",
        description: "enable a plugin",
    },
    CommandSpec {
        name: "/disable",
        args: "<name>",
        description: "disable and unload a plugin",
    },
    CommandSpec {
        name: "/delete",
        args: "<name>",
        description: "disable and delete a plugin file",
    },
    CommandSpec {
        name: "/logs",
        args: "",
        description: "show host logs",
    },
    CommandSpec {
        name: "/new",
        args: "",
        description: "start a new session tab",
    },
    CommandSpec {
        name: "/quit",
        args: "",
        description: "exit",
    },
];

#[derive(Clone, Debug)]
pub struct ShellResponse {
    pub messages: Vec<UiTranscriptEntry>,
    pub exit: bool,
}

fn key_catalog(manager: &Manager) -> Vec<UiProviderKeyInfo> {
    let stored: BTreeSet<String> = read_secret_keys(manager.data_dir())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for provider in manager.provider_keys() {
        if !seen.insert(provider.secret_key.clone()) {
            continue;
        }
        entries.push(UiProviderKeyInfo {
            configured: stored.contains(&provider.secret_key),
            key: provider.secret_key,
            provider_id: provider.provider_id,
            display_name: provider.display_name,
        });
    }
    for key in stored {
        if seen.insert(key.clone()) {
            entries.push(UiProviderKeyInfo {
                key,
                provider_id: String::new(),
                display_name: String::new(),
                configured: true,
            });
        }
    }
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    entries
}

fn provider_control_lines(manager: &Manager, session_id: u64, payload: &str) -> Vec<String> {
    let results = manager.route_capability_with_context(
        CAP_CHAT_MESSAGE,
        METHOD_CHAT_CONTROL,
        payload.as_bytes(),
        session_id,
        0,
    );
    let mut lines = Vec::new();
    for result in results {
        match result.result {
            Ok(bytes) => lines.push(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) if error.status == STATUS_UNSUPPORTED => {}
            Err(error) => lines.push(format!(
                "{} {}: error: {error}",
                result.plugin, result.version
            )),
        }
    }
    if lines.is_empty() {
        lines.push("No chat plugin handled provider control (enable microproviders).".to_string());
    }
    lines
}

impl ShellResponse {
    fn new(messages: Vec<UiTranscriptEntry>, exit: bool) -> Self {
        Self { messages, exit }
    }
}

/// Returns the identity of an active `ui.shell` plugin, if one exists.
pub fn active_ui_plugin(manager: &Manager) -> Option<String> {
    manager
        .active_plugins()
        .into_iter()
        .find(|plugin| plugin.provided & CAP_UI_SHELL != 0)
        .map(|plugin| plugin.identity)
}

pub fn command_usage(spec: &CommandSpec) -> String {
    if spec.args.is_empty() {
        spec.name.to_string()
    } else {
        format!("{} {}", spec.name, spec.args)
    }
}

pub fn completion_eligible(buffer: &str) -> bool {
    buffer.starts_with('/') && !buffer.chars().any(char::is_whitespace)
}

pub fn completion_matches(buffer: &str) -> Vec<&'static CommandSpec> {
    if !completion_eligible(buffer) {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(buffer))
        .collect()
}

pub fn help_lines() -> Vec<String> {
    let mut lines = vec!["Commands:".to_string()];
    for spec in COMMANDS {
        lines.push(format!(
            "  {:<24} {}",
            command_usage(spec),
            spec.description
        ));
    }
    lines.push("Plain text is sent to enabled chat plugins.".to_string());
    lines
}

pub fn consent_card_lines(file: &PluginFileView) -> Vec<String> {
    let mut lines = vec![
        "--- Plugin consent ---".to_string(),
        format!("{} {}", file.identity, file.version),
    ];
    if !file.description.is_empty() {
        lines.push(file.description.clone());
    }
    lines.push(format!("path: {}", file.path.display()));
    lines.push(format!("hash: {}", file.hash));
    lines.push(format!("provides: {}", format_bits(file.provided, false)));
    lines.push(format!("requests: {}", format_bits(file.requested, true)));
    lines
}

pub fn startup_lines(manager: &Manager) -> Vec<String> {
    let files = manager.plugin_files();
    let pending = manager.pending_consent();
    let active_count = manager.active_plugins().len();
    let invalid_count = manager.invalid_files().len();
    let mut lines = Vec::new();
    if files.is_empty() && pending.is_empty() && active_count == 0 && invalid_count == 0 {
        lines.push(format!(
            "Microchat watching {} — no plugins found. Type /help for commands.",
            manager.plugins_dir().display()
        ));
    } else {
        lines.push(format!(
            "Microchat watching {} — {} active, {} file(s), {} need consent. Type /help.",
            manager.plugins_dir().display(),
            active_count,
            files.len(),
            pending.len()
        ));
    }
    if invalid_count > 0 {
        lines.push(format!(
            "{invalid_count} invalid plugin file(s); see /plugins."
        ));
    }
    lines
}

fn enqueue_consent(
    file: PluginFileView,
    queue: &mut VecDeque<PluginFileView>,
    prompted: &mut HashSet<String>,
) -> bool {
    if prompted.insert(file.hash.clone()) {
        queue.push_back(file);
        true
    } else {
        false
    }
}

fn handle_consent_answer(
    manager: &Manager,
    card: &PluginFileView,
    answer: &str,
    prompted: &mut HashSet<String>,
) -> (bool, Vec<String>) {
    let answer = answer.trim().to_ascii_lowercase();
    match answer.as_str() {
        "" | "l" | "later" | "s" | "skip" => {
            prompted.remove(&card.hash);
            (
                true,
                vec![format!(
                    "Left pending. Use /accept {} or /deny {} later.",
                    card.identity, card.identity
                )],
            )
        }
        "y" | "yes" => (true, accept_file_lines(manager, card)),
        "n" | "no" => (true, deny_file_lines(manager, card)),
        _ => (
            false,
            vec![
                "Answer y to accept, n to deny, or press Enter to decide later.".to_string(),
            ],
        ),
    }
}

fn short_hash(hash: &str) -> &str {
    let end = hash.len().min(8);
    &hash[..end]
}

fn describe_file(file: &PluginFileView) -> String {
    format!(
        "{} {} [{}]",
        file.identity,
        file.version,
        short_hash(&file.hash)
    )
}

fn summarize_files(files: &[&PluginFileView]) -> String {
    files
        .iter()
        .map(|file| describe_file(file))
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_file(manager: &Manager, selector: &str) -> Result<PluginFileView, String> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err("missing plugin name or hash".into());
    }
    let files = manager.plugin_files();
    if let Some(file) = files.iter().find(|file| file.hash == selector) {
        return Ok(file.clone());
    }
    let exact: Vec<_> = files
        .iter()
        .filter(|file| file.identity == selector)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        return Err(format!(
            "ambiguous plugin '{}': {}",
            selector,
            summarize_files(&exact)
        ));
    }
    let matches: Vec<_> = files
        .iter()
        .filter(|file| file.hash.starts_with(selector) || file.identity.contains(selector))
        .collect();
    match matches.len() {
        0 => Err(format!("no plugin file matches '{selector}'")),
        1 => Ok(matches[0].clone()),
        _ => Err(format!(
            "ambiguous plugin '{}': {}",
            selector,
            summarize_files(&matches)
        )),
    }
}

fn resolve_identity(manager: &Manager, selector: &str) -> Result<String, String> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err("missing plugin name".into());
    }
    let mut identities = BTreeSet::new();
    for file in manager.plugin_files() {
        identities.insert(file.identity);
    }
    for active in manager.active_plugins() {
        identities.insert(active.identity);
    }
    if identities.contains(selector) {
        return Ok(selector.to_string());
    }
    let matches: Vec<_> = identities
        .iter()
        .filter(|identity| identity.contains(selector))
        .cloned()
        .collect();
    match matches.len() {
        0 => Err(format!("no plugin matches '{selector}'")),
        1 => Ok(matches[0].clone()),
        _ => Err(format!(
            "ambiguous plugin '{}': {}",
            selector,
            matches.join(", ")
        )),
    }
}

fn plugin_lines(manager: &Manager) -> Vec<String> {
    let mut lines = Vec::new();
    let files = manager.plugin_files();
    if files.is_empty() {
        lines.push(format!(
            "No plugin files in {}.",
            manager.plugins_dir().display()
        ));
    } else {
        lines.push(format!("Plugins ({}):", files.len()));
        for file in &files {
            let decision = match file.decision {
                ConsentStatus::Pending => "needs consent",
                ConsentStatus::Approved => "approved",
                ConsentStatus::Denied => "denied",
            };
            let mut state = vec![decision];
            if file.identity_disabled {
                state.push("disabled");
            }
            if file.active {
                state.push("active");
            }
            lines.push(format!(
                "  {} {} — {}",
                file.identity,
                file.version,
                state.join(", ")
            ));
            if let Some(error) = &file.load_error {
                lines.push(format!("    load error: {error}"));
            }
        }
    }
    let invalid = manager.invalid_files();
    if !invalid.is_empty() {
        lines.push(format!("Invalid plugin files ({}):", invalid.len()));
        for bad in &invalid {
            lines.push(format!("  {}: {}", bad.path.display(), bad.error));
        }
    }
    let active_without_file: Vec<_> = manager
        .active_plugins()
        .into_iter()
        .filter(|active| {
            !files
                .iter()
                .any(|file| file.path == active.path && file.hash == active.hash)
        })
        .collect();
    if !active_without_file.is_empty() {
        lines.push(format!(
            "Running plugins without a current file ({}):",
            active_without_file.len()
        ));
        for active in &active_without_file {
            let source = match active.source {
                SourceStatus::Present => "source present",
                SourceStatus::Missing => "source file missing",
                SourceStatus::Replaced => "source file replaced by another version",
            };
            lines.push(format!(
                "  {} {} — running; {}",
                active.identity, active.version, source
            ));
        }
    }
    lines
}

fn logs_lines(manager: &Manager) -> Vec<String> {
    let logs = manager.logs();
    if logs.is_empty() {
        vec!["(no host logs)".to_string()]
    } else {
        logs.into_iter()
            .map(|log| format!("[{}] level {}: {}", log.plugin, log.level, log.message))
            .collect()
    }
}

fn delete_outcome_line(outcome: DeleteOutcome) -> String {
    match outcome {
        DeleteOutcome::Deleted(path) => format!("deleted {}", path.display()),
        DeleteOutcome::AlreadyMissing(path) => {
            format!("source already missing: {}", path.display())
        }
        DeleteOutcome::SkippedReplaced {
            path,
            expected_hash,
            found_hash,
        } => format!(
            "did not delete {}: file now contains hash {} (disabled version was {})",
            path.display(),
            found_hash,
            expected_hash
        ),
        DeleteOutcome::DeleteFailed { path, error } => format!(
            "plugin disabled and unloaded, but deleting {} failed: {error}",
            path.display()
        ),
        DeleteOutcome::NoSource => {
            "plugin disabled; no source file found to delete".to_string()
        }
    }
}

fn accept_file_lines(manager: &Manager, file: &PluginFileView) -> Vec<String> {
    match manager.accept_hash(&file.hash) {
        Ok(()) => match manager
            .plugin_files()
            .into_iter()
            .find(|current| current.hash == file.hash)
        {
            Some(current) if current.load_error.is_some() => vec![format!(
                "Accepted {} {}, but it failed to load; see /plugins.",
                file.identity, file.version
            )],
            Some(current) if current.identity_disabled => vec![format!(
                "Accepted {} {}; plugin remains disabled (use /enable {}).",
                file.identity, file.version, file.identity
            )],
            Some(current) if current.active => {
                vec![format!(
                    "Accepted {} {} (active).",
                    file.identity, file.version
                )]
            }
            _ => vec![format!("Accepted {} {}.", file.identity, file.version)],
        },
        Err(error) => vec![format!("accept failed: {error}")],
    }
}

fn deny_file_lines(manager: &Manager, file: &PluginFileView) -> Vec<String> {
    match manager.deny_hash(&file.hash) {
        Ok(()) => {
            let older_active = manager
                .active_plugins()
                .iter()
                .any(|active| active.identity == file.identity);
            if older_active {
                vec![format!(
                    "Denied {} {} (existing active version remains running).",
                    file.identity, file.version
                )]
            } else {
                vec![format!("Denied {} {}.", file.identity, file.version)]
            }
        }
        Err(error) => vec![format!("deny failed: {error}")],
    }
}

fn enable_identity_lines(manager: &Manager, identity: &str) -> Vec<String> {
    match manager.enable_identity(identity) {
        Ok(()) => {
            if manager
                .active_plugins()
                .iter()
                .any(|active| active.identity == identity)
            {
                return vec![format!("Enabled {identity} (active).")];
            }
            match manager
                .plugin_files()
                .into_iter()
                .find(|file| file.identity == identity)
            {
                Some(file) if file.decision == ConsentStatus::Pending => vec![format!(
                    "Enabled {identity}; it still needs consent (use /accept {identity})."
                )],
                Some(file) if file.decision == ConsentStatus::Denied => vec![format!(
                    "Enabled {identity}; its file is denied (use /accept {identity} first)."
                )],
                Some(file) if file.load_error.is_some() => vec![format!(
                    "Enabled {identity}, but it failed to load; see /plugins."
                )],
                _ => vec![format!("Enabled {identity}.")],
            }
        }
        Err(error) => vec![format!("enable failed: {error}")],
    }
}

fn discovered_messages(
    manager: &Manager,
    path: &PathBuf,
    hash: &str,
    changed: bool,
    queue: &mut VecDeque<PluginFileView>,
    prompted: &mut HashSet<String>,
    consent_prompt_active: bool,
    out: &mut Vec<String>,
) {
    if let Some(file) = manager
        .plugin_files()
        .into_iter()
        .find(|file| file.path == *path && file.hash == hash)
    {
        match file.decision {
            ConsentStatus::Pending => {
                let label = format!("{} {}", file.identity, file.version);
                if enqueue_consent(file, queue, prompted) && consent_prompt_active {
                    out.push(format!("Plugin {label} is waiting for consent."));
                }
            }
            ConsentStatus::Denied => {}
            ConsentStatus::Approved => {
                if file.identity_disabled {
                    out.push(format!(
                        "Plugin {} {} is approved but disabled. Use /enable {}.",
                        file.identity, file.version, file.identity
                    ));
                } else if file.active {
                    if changed {
                        out.push(format!(
                            "Updated plugin {} {} is active.",
                            file.identity, file.version
                        ));
                    } else {
                        out.push(format!(
                            "Plugin {} {} is active.",
                            file.identity, file.version
                        ));
                    }
                } else if file.load_error.is_some() {
                    out.push(format!(
                        "Plugin {} {} failed to load; see /plugins.",
                        file.identity, file.version
                    ));
                } else {
                    out.push(format!(
                        "Plugin {} {} is approved but not active; see /plugins.",
                        file.identity, file.version
                    ));
                }
            }
        }
        return;
    }
    if let Some(bad) = manager
        .invalid_files()
        .into_iter()
        .find(|bad| bad.path == *path)
    {
        out.push(format!(
            "Invalid plugin file {}: {}",
            bad.path.display(),
            bad.error
        ));
    } else {
        out.push(format!("Plugin file changed: {}", path.display()));
    }
}

fn handle_fs_event_raw(
    manager: &Manager,
    event: FsEvent,
    queue: &mut VecDeque<PluginFileView>,
    prompted: &mut HashSet<String>,
    consent_prompt_active: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    match event {
        FsEvent::Added { path, hash } => {
            discovered_messages(
                manager,
                &path,
                &hash,
                false,
                queue,
                prompted,
                consent_prompt_active,
                &mut out,
            );
        }
        FsEvent::Changed {
            path, new_hash, ..
        } => {
            if let Some(old) = manager
                .active_plugins()
                .into_iter()
                .find(|active| active.path == path && active.hash != new_hash)
            {
                out.push(format!(
                    "Source file for active plugin {} {} changed; old version remains running until the new file is accepted or disabled.",
                    old.identity, old.version
                ));
            }
            discovered_messages(
                manager,
                &path,
                &new_hash,
                true,
                queue,
                prompted,
                consent_prompt_active,
                &mut out,
            );
        }
        FsEvent::Removed { path } => {
            if let Some(active) = manager
                .active_plugins()
                .into_iter()
                .find(|active| active.path == path && active.source == SourceStatus::Missing)
            {
                out.push(format!(
                    "Plugin file removed: {} (active plugin {} {} is still running).",
                    path.display(),
                    active.identity,
                    active.version
                ));
            } else {
                out.push(format!("Plugin file removed: {}.", path.display()));
            }
        }
    }
    out
}

fn classify_text(text: &str) -> UiTranscriptKind {
    let lower = text.to_ascii_lowercase();
    if lower.contains("failed")
        || lower.contains("error")
        || lower.contains("ambiguous")
        || lower.contains("unknown command")
        || lower.contains("usage:")
        || lower.starts_with("accept:")
        || lower.starts_with("deny:")
        || lower.starts_with("enable:")
        || lower.starts_with("disable:")
        || lower.starts_with("delete:")
        || lower.contains("did not delete")
        || lower.contains("invalid plugin")
    {
        UiTranscriptKind::Error
    } else {
        UiTranscriptKind::Info
    }
}

#[derive(Clone, Debug)]
pub struct SecretPrompt {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Debug)]
struct ActivePrompt {
    message_id: u64,
    awaiting: usize,
}

struct ShellTab {
    session_id: u64,
    title: String,
    transcript: Vec<UiTranscriptEntry>,
    queued: VecDeque<String>,
    active: Option<ActivePrompt>,
    activity: Option<String>,
}

pub struct ShellSession {
    manager: Arc<Manager>,
    tabs: Vec<ShellTab>,
    active_tab: usize,
    next_tab_number: u64,
    consent_queue: VecDeque<PluginFileView>,
    prompted: HashSet<String>,
    current_consent: Option<PluginFileView>,
    secret_prompt: Option<SecretPrompt>,
    provider_keys: Vec<UiProviderKeyInfo>,
    key_picker_open: bool,
}

impl ShellSession {
    pub fn new(manager: Arc<Manager>) -> Self {
        let session_id = manager.create_session("Session 1");
        let provider_keys = key_catalog(&manager);
        let mut transcript = Vec::new();
        for line in startup_lines(&manager) {
            let kind = classify_text(&line);
            transcript.push(UiTranscriptEntry::new(kind, line));
        }
        let mut shell = Self {
            manager,
            tabs: vec![ShellTab {
                session_id,
                title: "Session 1".to_string(),
                transcript,
                queued: VecDeque::new(),
                active: None,
                activity: None,
            }],
            active_tab: 0,
            next_tab_number: 2,
            consent_queue: VecDeque::new(),
            prompted: HashSet::new(),
            current_consent: None,
            secret_prompt: None,
            provider_keys,
            key_picker_open: false,
        };
        for file in shell.manager.pending_consent() {
            enqueue_consent(file, &mut shell.consent_queue, &mut shell.prompted);
        }
        shell.activate_next_card();
        shell
    }

    pub fn manager(&self) -> &Arc<Manager> {
        &self.manager
    }

    pub fn current_consent(&self) -> Option<&PluginFileView> {
        self.current_consent.as_ref()
    }

    pub fn consent_card_key(&self) -> Option<&str> {
        self.current_consent.as_ref().map(|card| card.hash.as_str())
    }

    pub fn secret_prompt(&self) -> Option<&SecretPrompt> {
        self.secret_prompt.as_ref()
    }

    pub fn provider_keys(&self) -> &[UiProviderKeyInfo] {
        &self.provider_keys
    }

    pub fn key_picker_open(&self) -> bool {
        self.key_picker_open && !self.provider_keys.is_empty()
    }

    pub fn cancel_key_picker(&mut self) -> bool {
        let was_open = self.key_picker_open;
        self.key_picker_open = false;
        was_open
    }

    fn refresh_provider_keys(&mut self) {
        self.provider_keys = key_catalog(&self.manager);
    }

    fn active_session_id(&self) -> u64 {
        self.tabs
            .get(self.active_tab)
            .map(|tab| tab.session_id)
            .unwrap_or(0)
    }

    pub fn transcript(&self) -> &[UiTranscriptEntry] {
        self.tabs
            .get(self.active_tab)
            .map(|tab| tab.transcript.as_slice())
            .unwrap_or(&[])
    }

    pub fn is_active_busy(&self) -> bool {
        self.tabs
            .get(self.active_tab)
            .and_then(|tab| tab.active.as_ref())
            .is_some()
    }

    pub fn activate_tab(&mut self, session_id: u64) -> bool {
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.session_id == session_id)
        {
            self.active_tab = index;
            true
        } else {
            false
        }
    }

    fn record_lines(&mut self, lines: Vec<String>) -> Vec<UiTranscriptEntry> {
        let entries: Vec<_> = lines
            .into_iter()
            .map(|line| {
                let kind = classify_text(&line);
                UiTranscriptEntry::new(kind, line)
            })
            .collect();
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.transcript.extend(entries.iter().cloned());
        }
        entries
    }

    fn append_entry(&mut self, tab_index: usize, entry: UiTranscriptEntry) -> UiTranscriptEntry {
        if let Some(tab) = self.tabs.get_mut(tab_index) {
            tab.transcript.push(entry.clone());
        }
        entry
    }

    fn pump_tab_queue(&mut self, tab_index: usize) -> Vec<UiTranscriptEntry> {
        let mut immediate = Vec::new();
        loop {
            let Some(tab) = self.tabs.get(tab_index) else {
                return immediate;
            };
            if tab.active.is_some() {
                return immediate;
            }
            let Some(content) = self
                .tabs
                .get_mut(tab_index)
                .and_then(|tab| tab.queued.pop_front())
            else {
                if let Some(tab) = self.tabs.get_mut(tab_index) {
                    tab.activity = None;
                }
                return immediate;
            };
            let session_id = self.tabs[tab_index].session_id;
            match self.manager.start_session_message(session_id, &content) {
                Ok((_message_id, 0)) => {
                    immediate.push(self.append_entry(
                        tab_index,
                        UiTranscriptEntry::new(
                            UiTranscriptKind::Error,
                            "No chat plugin is enabled. Type /help for commands.",
                        ),
                    ));
                }
                Ok((message_id, awaiting)) => {
                    if let Some(tab) = self.tabs.get_mut(tab_index) {
                        tab.active = Some(ActivePrompt {
                            message_id,
                            awaiting,
                        });
                        tab.activity = Some("Starting request…".to_string());
                    }
                    return immediate;
                }
                Err(error) => {
                    immediate.push(self.append_entry(
                        tab_index,
                        UiTranscriptEntry::new(
                            UiTranscriptKind::Error,
                            format!("chat failed: {error}"),
                        ),
                    ));
                }
            }
        }
    }

    /// Applies asynchronous chat job events posted by plugins/workers.
    pub fn pump_events(&mut self) -> ShellResponse {
        let events = self.manager.drain_host_events();
        let mut emitted = Vec::new();
        for event in events {
            if event.kind != HOST_EVENT_CHAT_JOB {
                continue;
            }
            let Ok(job) = decode_provider::<ChatJobEvent>(&event.payload) else {
                continue;
            };
            let Some(tab_index) = self.tabs.iter().position(|tab| {
                tab.session_id == job.session_id
                    && tab
                        .active
                        .as_ref()
                        .is_some_and(|active| active.message_id == job.message_id)
            }) else {
                continue;
            };
            if !job.done {
                if !job.stage.is_empty() {
                    if let Some(tab) = self.tabs.get_mut(tab_index) {
                        tab.activity = Some(job.stage);
                    }
                }
                continue;
            }
            if job.ok {
                let entry = UiTranscriptEntry::new(
                    UiTranscriptKind::ChatPlugin,
                    format!("{} {}: {}", event.plugin, event.version, job.reply),
                );
                emitted.push(self.append_entry(tab_index, entry));
                if let Some(stats) = job.stats.as_ref() {
                    let entry = UiTranscriptEntry::new(
                        UiTranscriptKind::Stats,
                        format_chat_stats(stats),
                    );
                    emitted.push(self.append_entry(tab_index, entry));
                }
                self.manager
                    .append_assistant_message(job.session_id, &job.reply);
            } else {
                let entry = UiTranscriptEntry::new(
                    UiTranscriptKind::Error,
                    format!("{} {}: error: {}", event.plugin, event.version, job.error),
                );
                emitted.push(self.append_entry(tab_index, entry));
            }
            let mut finished = false;
            if let Some(tab) = self.tabs.get_mut(tab_index) {
                if let Some(active) = tab.active.as_mut() {
                    active.awaiting = active.awaiting.saturating_sub(1);
                    if active.awaiting == 0 {
                        finished = true;
                    }
                }
                if finished {
                    tab.active = None;
                    tab.activity = None;
                }
            }
            if finished {
                let _ = self.pump_tab_queue(tab_index);
            }
        }
        ShellResponse::new(emitted, false)
    }

    fn new_tab(&mut self) -> Vec<String> {
        let source_session = self.active_session_id();
        let title = format!("Session {}", self.next_tab_number);
        self.next_tab_number += 1;
        let session_id = self.manager.create_session(title.clone());
        let _ = provider_control_lines(
            &self.manager,
            session_id,
            &format!("new {source_session}"),
        );
        self.tabs.push(ShellTab {
            session_id,
            title: title.clone(),
            transcript: Vec::new(),
            queued: VecDeque::new(),
            active: None,
            activity: None,
        });
        self.active_tab = self.tabs.len() - 1;
        vec![format!("Started new session: {title}.")]
    }

    fn activate_next_card(&mut self) -> bool {
        if self.current_consent.is_some() || self.secret_prompt.is_some() {
            return false;
        }
        let Some(file) = self.consent_queue.pop_front() else {
            return false;
        };
        self.current_consent = Some(file);
        true
    }

    pub fn handle_fs(&mut self, event: FsEvent) -> ShellResponse {
        let consent_prompt_active = self.current_consent.is_some();
        let lines = handle_fs_event_raw(
            &self.manager,
            event,
            &mut self.consent_queue,
            &mut self.prompted,
            consent_prompt_active,
        );
        let messages = self.record_lines(lines);
        self.activate_next_card();
        self.refresh_provider_keys();
        ShellResponse::new(messages, false)
    }

    pub fn submit_line(&mut self, line: &str) -> ShellResponse {
        if let Some(prompt) = self.secret_prompt.clone() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                self.secret_prompt = None;
                let messages = self.record_lines(vec![format!(
                    "Cancelled API key entry for {}.",
                    prompt.key
                )]);
                self.activate_next_card();
                return ShellResponse::new(messages, false);
            }
            let messages = match write_secret(self.manager.data_dir(), &prompt.key, trimmed) {
                Ok(()) => {
                    self.secret_prompt = None;
                    self.activate_next_card();
                    self.refresh_provider_keys();
                    self.record_lines(vec![format!("Saved API key for {}.", prompt.key)])
                }
                Err(error) => self.record_lines(vec![format!("key failed: {error}")]),
            };
            return ShellResponse::new(messages, false);
        }
        if let Some(card) = self.current_consent.clone() {
            let (resolved, lines) =
                handle_consent_answer(&self.manager, &card, line, &mut self.prompted);
            let messages = self.record_lines(lines);
            if resolved {
                self.current_consent = None;
                self.activate_next_card();
                self.refresh_provider_keys();
            }
            return ShellResponse::new(messages, false);
        }
        self.key_picker_open = false;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            return ShellResponse::new(Vec::new(), false);
        }

        if !trimmed.starts_with('/') {
            let echo = format!("> {trimmed}");
            let tab_index = self.active_tab;
            self.append_entry(
                tab_index,
                UiTranscriptEntry::new(UiTranscriptKind::ChatUser, echo),
            );
            if let Some(tab) = self.tabs.get_mut(tab_index) {
                tab.queued.push_back(trimmed.to_string());
            }
            let messages = self.pump_tab_queue(tab_index);
            return ShellResponse::new(messages, false);
        }

        let echo = format!("> {trimmed}");
        let tab_index = self.active_tab;
        self.append_entry(
            tab_index,
            UiTranscriptEntry::new(UiTranscriptKind::Command, echo),
        );
        let (exit, lines) = self.execute_command(trimmed);
        self.refresh_provider_keys();
        let messages = self.record_lines(lines);
        if !exit {
            self.activate_next_card();
        }
        ShellResponse::new(messages, exit)
    }

    fn execute_command(&mut self, trimmed: &str) -> (bool, Vec<String>) {
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or_default().to_ascii_lowercase();
        let argument = parts.next().map(str::trim).filter(|arg| !arg.is_empty());
        match command.as_str() {
            "/help" => (false, help_lines()),
            "/plugins" => (false, plugin_lines(&self.manager)),
            "/scan" => {
                let mut lines = Vec::new();
                match self.manager.scan() {
                    Ok(events) => {
                        lines.push(format!("Scan complete: {} change(s).", events.len()));
                        for event in events {
                            lines.extend(handle_fs_event_raw(
                                &self.manager,
                                event,
                                &mut self.consent_queue,
                                &mut self.prompted,
                                false,
                            ));
                        }
                    }
                    Err(error) => lines.push(format!("Scan failed: {error}")),
                }
                (false, lines)
            }
            "/accept" => match argument {
                Some(selector) => match resolve_file(&self.manager, selector) {
                    Ok(file) => (false, accept_file_lines(&self.manager, &file)),
                    Err(error) => (false, vec![format!("accept: {error}")]),
                },
                None => (
                    false,
                    vec!["Usage: /accept <plugin name or hash prefix>".to_string()],
                ),
            },
            "/deny" => match argument {
                Some(selector) => match resolve_file(&self.manager, selector) {
                    Ok(file) => (false, deny_file_lines(&self.manager, &file)),
                    Err(error) => (false, vec![format!("deny: {error}")]),
                },
                None => (
                    false,
                    vec!["Usage: /deny <plugin name or hash prefix>".to_string()],
                ),
            },
            "/enable" => match argument {
                Some(selector) => match resolve_identity(&self.manager, selector) {
                    Ok(identity) => (false, enable_identity_lines(&self.manager, &identity)),
                    Err(error) => (false, vec![format!("enable: {error}")]),
                },
                None => (false, vec!["Usage: /enable <plugin name>".to_string()]),
            },
            "/disable" => match argument {
                Some(selector) => match resolve_identity(&self.manager, selector) {
                    Ok(identity) => match self.manager.disable_identity(&identity) {
                        Ok(()) => (false, vec![format!("Disabled {identity}.")]),
                        Err(error) => (false, vec![format!("disable failed: {error}")]),
                    },
                    Err(error) => (false, vec![format!("disable: {error}")]),
                },
                None => (false, vec!["Usage: /disable <plugin name>".to_string()]),
            },
            "/delete" => match argument {
                Some(selector) => match resolve_identity(&self.manager, selector) {
                    Ok(identity) => match self.manager.disable_and_delete(&identity) {
                        Ok(outcome) => (false, vec![delete_outcome_line(outcome)]),
                        Err(error) => (false, vec![format!("delete failed: {error}")]),
                    },
                    Err(error) => (false, vec![format!("delete: {error}")]),
                },
                None => (false, vec!["Usage: /delete <plugin name>".to_string()]),
            },
            "/providers" => {
                let session_id = self.active_session_id();
                (false, provider_control_lines(&self.manager, session_id, "providers"))
            }
            "/provider" => match argument {
                Some(id) => {
                    let session_id = self.active_session_id();
                    (
                        false,
                        provider_control_lines(
                            &self.manager,
                            session_id,
                            &format!("provider {id}"),
                        ),
                    )
                }
                None => (false, vec!["Usage: /provider <provider id>".to_string()]),
            },
            "/model" => match argument {
                Some(id) => {
                    let session_id = self.active_session_id();
                    (
                        false,
                        provider_control_lines(
                            &self.manager,
                            session_id,
                            &format!("model {id}"),
                        ),
                    )
                }
                None => (false, vec!["Usage: /model <model id>".to_string()]),
            },
            "/key" => match argument {
                Some(key) => {
                    let resolved = self
                        .provider_keys
                        .iter()
                        .find(|info| info.key == key || (!info.provider_id.is_empty() && info.provider_id == key))
                        .map(|info| info.key.clone())
                        .unwrap_or_else(|| key.to_string());
                    if !valid_secret_key(&resolved) {
                        (
                            false,
                            vec![
                                "Key name must use letters, digits, '.', '_' or '-'.".to_string(),
                            ],
                        )
                    } else {
                        let label = format!("API key for {resolved}");
                        self.secret_prompt = Some(SecretPrompt {
                            key: resolved.clone(),
                            label: label.clone(),
                        });
                        (
                            false,
                            vec![format!(
                                "Enter {label} (input hidden). Press Enter on an empty line to cancel."
                            )],
                        )
                    }
                }
                None => (
                    false,
                    vec!["Usage: /key <provider key name>".to_string()],
                ),
            },
            "/keys" => {
                self.refresh_provider_keys();
                if self.provider_keys.is_empty() {
                    (
                        false,
                        vec![
                            "No provider API keys available. Approve and enable a provider plugin, or use /key <name>."
                                .to_string(),
                        ],
                    )
                } else {
                    self.key_picker_open = true;
                    let mut lines =
                        vec!["API keys (select one to set or change):".to_string()];
                    for info in &self.provider_keys {
                        let label = if info.display_name.is_empty() {
                            info.key.clone()
                        } else {
                            format!("{} ({})", info.key, info.display_name)
                        };
                        let status = if info.configured { "set" } else { "missing" };
                        lines.push(format!("  {label} — {status} — /key {}", info.key));
                    }
                    (false, lines)
                }
            }
            "/logs" => (false, logs_lines(&self.manager)),
            "/new" => (false, self.new_tab()),
            "/quit" | "/exit" => (true, Vec::new()),
            _ => (
                false,
                vec![format!("Unknown command {command}. Type /help.")],
            ),
        }
    }

    pub fn ui_snapshot(&self) -> UiSnapshot {
        let files = self.manager.plugin_files();
        let invalid = self.manager.invalid_files();
        let active = self.manager.active_plugins();

        let active_without_file = active
            .iter()
            .filter(|active| {
                !files
                    .iter()
                    .any(|file| file.path == active.path && file.hash == active.hash)
            })
            .map(|active| UiActivePluginInfo {
                identity: active.identity.clone(),
                version: active.version.clone(),
                source: match active.source {
                    SourceStatus::Present => "source present".to_string(),
                    SourceStatus::Missing => "source file missing".to_string(),
                    SourceStatus::Replaced => {
                        "source file replaced by another version".to_string()
                    }
                },
            })
            .collect();

        let logs_all = self.manager.logs();
        let log_start = logs_all.len().saturating_sub(200);
        let logs = logs_all[log_start..]
            .iter()
            .map(|log| UiLogInfo {
                plugin: log.plugin.clone(),
                level: log.level,
                message: log.message.clone(),
            })
            .collect();

        let active_tab = self.tabs.get(self.active_tab);
        let transcript_start = active_tab
            .map(|tab| tab.transcript.len().saturating_sub(2000))
            .unwrap_or(0);
        let transcript = active_tab
            .map(|tab| tab.transcript[transcript_start..].to_vec())
            .unwrap_or_default();
        let tabs: Vec<UiTabInfo> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| UiTabInfo {
                session_id: tab.session_id,
                title: tab.title.clone(),
                active: index == self.active_tab,
                busy: tab.active.is_some(),
            })
            .collect();
        let activity = active_tab.and_then(|tab| tab.activity.clone());

        let consent = self.current_consent.as_ref().map(|card| UiConsentCard {
            identity: card.identity.clone(),
            version: card.version.clone(),
            description: card.description.clone(),
            path: card.path.to_string_lossy().into_owned(),
            hash: card.hash.clone(),
            provided: format_bits(card.provided, false),
            requested: format_bits(card.requested, true),
        });

        UiSnapshot {
            plugins_dir: self.manager.plugins_dir().to_string_lossy().into_owned(),
            data_dir: self.manager.data_dir().to_string_lossy().into_owned(),
            session_id: self.active_session_id(),
            commands: COMMANDS
                .iter()
                .map(|spec| UiCommandInfo {
                    name: spec.name.to_string(),
                    args: spec.args.to_string(),
                    description: spec.description.to_string(),
                })
                .collect(),
            files: files
                .iter()
                .map(|file| UiFileInfo {
                    path: file.path.to_string_lossy().into_owned(),
                    identity: file.identity.clone(),
                    version: file.version.clone(),
                    description: file.description.clone(),
                    hash: file.hash.clone(),
                    provided: format_bits(file.provided, false),
                    requested: format_bits(file.requested, true),
                    decision: match file.decision {
                        ConsentStatus::Pending => UiDecision::Pending,
                        ConsentStatus::Approved => UiDecision::Approved,
                        ConsentStatus::Denied => UiDecision::Denied,
                    },
                    identity_disabled: file.identity_disabled,
                    active: file.active,
                    load_error: file.load_error.clone(),
                })
                .collect(),
            invalid_files: invalid
                .iter()
                .map(|bad| UiInvalidFileInfo {
                    path: bad.path.to_string_lossy().into_owned(),
                    error: bad.error.clone(),
                })
                .collect(),
            active_without_file,
            logs,
            consent,
            secret_prompt: self.secret_prompt.as_ref().map(|prompt| UiSecretPrompt {
                key: prompt.key.clone(),
                label: prompt.label.clone(),
            }),
            provider_keys: self.provider_keys.clone(),
            key_picker_open: self.key_picker_open(),
            transcript,
            tabs,
            activity,
        }
    }
}

fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_string()
}

fn format_duration(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn format_chat_stats(stats: &ChatRequestStats) -> String {
    let provider = if stats.provider_id.is_empty() {
        one_line(&stats.provider_name)
    } else {
        one_line(&stats.provider_id)
    };
    let model = if stats.model.is_empty() {
        one_line(&stats.requested_model)
    } else {
        one_line(&stats.model)
    };
    let mut parts = Vec::new();
    if !provider.is_empty() {
        parts.push(provider);
    }
    if !model.is_empty() {
        parts.push(model);
    }
    parts.push(format_duration(stats.duration_ms));
    parts.push(format!(
        "{} in / {} out / {} tok",
        stats.prompt_tokens, stats.completion_tokens, stats.total_tokens
    ));
    if stats.cached_tokens > 0 {
        parts.push(format!("{} cached", stats.cached_tokens));
    }
    if stats.tokens_per_second > 0.0 {
        parts.push(format!("{:.1} tok/s", stats.tokens_per_second));
    }
    let finish = one_line(&stats.finish_reason);
    if !finish.is_empty() {
        parts.push(finish);
    }
    if stats.attempts > 1 {
        parts.push(format!("{} attempts", stats.attempts));
    }
    format!("  ↳ {}", parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManagerConfig;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_manager(name: &str) -> (Arc<Manager>, PathBuf) {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("shell-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let plugins = root.join("plugins");
        let data = root.join("data");
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&data).unwrap();
        let config = ManagerConfig::new(&plugins, &data)
            .with_stable_interval(Duration::ZERO)
            .with_stability_attempts(1);
        let manager = Arc::new(Manager::new(config).unwrap());
        manager.scan().unwrap();
        (manager, root)
    }

    #[test]
    fn shell_session_runs_commands_and_builds_snapshot() {
        let (manager, root) = test_manager("commands");
        let mut shell = ShellSession::new(manager.clone());
        assert_eq!(shell.ui_snapshot().commands.len(), COMMANDS.len());

        let response = shell.submit_line("/help");
        assert!(!response.exit);
        assert_eq!(response.messages[0].text, "Commands:");
        assert!(shell
            .transcript()
            .iter()
            .any(|entry| entry.kind == UiTranscriptKind::Command && entry.text == "> /help"));

        let response = shell.submit_line("/plugins");
        assert!(response.messages[0]
            .text
            .starts_with("No plugin files in "));

        let response = shell.submit_line("hello");
        assert!(response.messages[0]
            .text
            .contains("No chat plugin is enabled"));
        let snapshot = shell.ui_snapshot();
        assert!(snapshot
            .transcript
            .iter()
            .any(|entry| entry.kind == UiTranscriptKind::ChatUser && entry.text == "> hello"));
        assert_eq!(snapshot.session_id, 1);
        assert_eq!(snapshot.plugins_dir, manager.plugins_dir().to_string_lossy());

        let response = shell.submit_line("/nope");
        assert_eq!(response.messages[0].text, "Unknown command /nope. Type /help.");
        assert!(shell.submit_line("/quit").exit);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn slash_completion_lists_all_commands() {
        let matches = completion_matches("/");
        assert_eq!(matches.len(), COMMANDS.len());
    }

    #[test]
    fn slash_completion_filters_as_letters_are_typed() {
        let matches = completion_matches("/pl");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "/plugins");
        let matches = completion_matches("/d");
        let names: Vec<_> = matches.iter().map(|spec| spec.name).collect();
        assert!(names.contains(&"/delete"));
        assert!(names.contains(&"/deny"));
        assert!(names.contains(&"/disable"));
    }

    #[test]
    fn slash_completion_closes_outside_command_token() {
        assert!(!completion_eligible("/plugins "));
        assert!(!completion_eligible("hello"));
        assert!(!completion_eligible(""));
        assert!(completion_eligible("/"));
        assert!(completion_eligible("/pl"));
    }

    #[test]
    fn consent_card_lines_match_existing_card_fields() {
        let file = PluginFileView {
            path: PathBuf::from("plugins/demo.so"),
            identity: "microchat.demo".into(),
            version: "1.2.3".into(),
            description: "demo plugin".into(),
            hash: "0123456789abcdef".into(),
            provided: microchat_api::CAP_CHAT_MESSAGE,
            requested: microchat_api::PERM_MODEL,
            decision: ConsentStatus::Pending,
            identity_disabled: false,
            active: false,
            load_error: None,
        };
        let lines = consent_card_lines(&file);
        assert_eq!(lines[0], "--- Plugin consent ---");
        assert_eq!(lines[1], "microchat.demo 1.2.3");
        assert_eq!(lines[2], "demo plugin");
        assert!(lines.contains(&"provides: chat.message".to_string()));
        assert!(lines.contains(&"requests: model.call".to_string()));
    }

    #[test]
    fn key_command_prompts_hidden_entry_and_never_echoes_secret() {
        let (manager, root) = test_manager("keys");
        let mut shell = ShellSession::new(manager.clone());
        let secret = "synthetic-secret-value-123";

        let response = shell.submit_line("/key opencode-go");
        assert!(response.messages[0].text.contains("input hidden"));
        let prompt = shell.secret_prompt().cloned().expect("secret prompt");
        assert_eq!(prompt.key, "opencode-go");
        let snapshot = shell.ui_snapshot();
        assert_eq!(
            snapshot.secret_prompt,
            Some(UiSecretPrompt {
                key: "opencode-go".into(),
                label: "API key for opencode-go".into(),
            })
        );

        let response = shell.submit_line(secret);
        assert_eq!(response.messages[0].text, "Saved API key for opencode-go.");
        assert!(shell.secret_prompt().is_none());
        assert!(!shell
            .transcript()
            .iter()
            .any(|entry| entry.text.contains(secret)));
        let stored = fs::read_to_string(manager.data_dir().join("secrets")).unwrap();
        assert!(stored.contains(&format!("opencode-go = {secret}")));

        let response = shell.submit_line("/keys");
        let text = response
            .messages
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("opencode-go"));
        assert!(!text.contains(secret));

        let response = shell.submit_line("/key bad name");
        assert!(response.messages[0].text.contains("Key name must use"));
        let response = shell.submit_line("/key commandcode-goat");
        assert!(response.messages[0].text.contains("input hidden"));
        let response = shell.submit_line("");
        assert!(response.messages[0].text.contains("Cancelled"));
        assert!(shell.secret_prompt().is_none());

        let response = shell.submit_line("/providers");
        assert!(response.messages[0].text.contains("No chat plugin handled"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn new_command_creates_switches_and_preserves_tabs() {
        let (manager, root) = test_manager("tabs");
        let mut shell = ShellSession::new(manager.clone());
        let first = shell.ui_snapshot();
        assert_eq!(first.tabs.len(), 1);
        assert_eq!(first.tabs[0].title, "Session 1");
        shell.submit_line("hello one");

        let response = shell.submit_line("/new");
        assert!(response.messages[0].text.contains("Session 2"));
        let snapshot = shell.ui_snapshot();
        assert_eq!(snapshot.tabs.len(), 2);
        assert!(snapshot.tabs[1].active);
        assert!(!snapshot.tabs[0].active);
        assert!(snapshot.transcript.iter().any(|entry| entry.text.contains("Session 2")));
        assert_ne!(snapshot.session_id, first.session_id);

        let second_id = snapshot.session_id;
        assert!(shell.activate_tab(first.session_id));
        let back = shell.ui_snapshot();
        assert!(back.tabs[0].active);
        assert!(back.transcript.iter().any(|entry| entry.text == "> hello one"));
        assert!(shell.activate_tab(second_id));
        assert_eq!(shell.ui_snapshot().session_id, second_id);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stats_line_formats_available_fields_compactly() {
        let stats = ChatRequestStats {
            provider_id: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            requested_model: "deepseek-v4.1-flash".into(),
            model: "deepseek-v4.1-flash".into(),
            duration_ms: 1250,
            attempts: 2,
            http_status: 200,
            prompt_tokens: 10,
            completion_tokens: 4,
            total_tokens: 14,
            cached_tokens: 3,
            reasoning_tokens: 0,
            tokens_per_second: 3.2,
            finish_reason: "stop".into(),
            response_id: "resp_1".into(),
        };
        let line = format_chat_stats(&stats);
        assert!(line.contains("opencode-go"));
        assert!(line.contains("deepseek-v4.1-flash"));
        assert!(line.contains("1.25s"));
        assert!(line.contains("10 in / 4 out / 14 tok"));
        assert!(line.contains("3 cached"));
        assert!(line.contains("3.2 tok/s"));
        assert!(line.contains("stop"));
        assert!(line.contains("2 attempts"));
    }
}
