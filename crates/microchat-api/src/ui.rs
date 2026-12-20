//! Host-driven full-screen UI protocol (`ui.shell`).
//!
//! The host sends a [`UiSnapshot`] on each `METHOD_UI_TICK` invocation. The
//! plugin draws the interface, handles terminal input, and returns one
//! [`UiAction`]. The host remains responsible for executing commands, consent
//! decisions, chat routing, and plugin management.

use std::fmt;

pub const UI_PROTOCOL_VERSION: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiActionKind {
    Tick = 0,
    Submit = 1,
    Quit = 2,
    SelectTab = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiAction {
    pub kind: UiActionKind,
    pub text: String,
}

impl UiAction {
    pub fn tick() -> Self {
        Self {
            kind: UiActionKind::Tick,
            text: String::new(),
        }
    }

    pub fn submit(text: impl Into<String>) -> Self {
        Self {
            kind: UiActionKind::Submit,
            text: text.into(),
        }
    }

    pub fn quit() -> Self {
        Self {
            kind: UiActionKind::Quit,
            text: String::new(),
        }
    }

    pub fn select_tab(session_id: impl Into<String>) -> Self {
        Self {
            kind: UiActionKind::SelectTab,
            text: session_id.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiTabInfo {
    pub session_id: u64,
    pub title: String,
    pub active: bool,
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiCommandInfo {
    pub name: String,
    pub args: String,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiDecision {
    Pending = 0,
    Approved = 1,
    Denied = 2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiFileInfo {
    pub path: String,
    pub identity: String,
    pub version: String,
    pub description: String,
    pub hash: String,
    pub provided: String,
    pub requested: String,
    pub decision: UiDecision,
    pub identity_disabled: bool,
    pub active: bool,
    pub load_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiInvalidFileInfo {
    pub path: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiActivePluginInfo {
    pub identity: String,
    pub version: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiLogInfo {
    pub plugin: String,
    pub level: u32,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiConsentCard {
    pub identity: String,
    pub version: String,
    pub description: String,
    pub path: String,
    pub hash: String,
    pub provided: String,
    pub requested: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiTranscriptKind {
    Info = 0,
    Error = 1,
    Command = 2,
    ChatUser = 3,
    ChatPlugin = 4,
    Consent = 5,
    Stats = 6,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiTranscriptEntry {
    pub kind: UiTranscriptKind,
    pub text: String,
}

impl UiTranscriptEntry {
    pub fn new(kind: UiTranscriptKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSecretPrompt {
    pub key: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiProviderKeyInfo {
    pub key: String,
    pub provider_id: String,
    pub display_name: String,
    pub configured: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSnapshot {
    pub plugins_dir: String,
    pub data_dir: String,
    pub session_id: u64,
    pub commands: Vec<UiCommandInfo>,
    pub files: Vec<UiFileInfo>,
    pub invalid_files: Vec<UiInvalidFileInfo>,
    pub active_without_file: Vec<UiActivePluginInfo>,
    pub logs: Vec<UiLogInfo>,
    pub consent: Option<UiConsentCard>,
    pub secret_prompt: Option<UiSecretPrompt>,
    pub provider_keys: Vec<UiProviderKeyInfo>,
    pub key_picker_open: bool,
    pub transcript: Vec<UiTranscriptEntry>,
    pub tabs: Vec<UiTabInfo>,
    pub activity: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiDecodeError;

impl fmt::Display for UiDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed ui.shell payload")
    }
}

impl std::error::Error for UiDecodeError {}

struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn bool(&mut self, value: bool) {
        self.u8(if value { 1 } else { 0 });
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn str(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.bytes.extend_from_slice(value.as_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            Some(text) => {
                self.u8(1);
                self.str(text);
            }
            None => self.u8(0),
        }
    }

    fn count(&mut self, len: usize) {
        self.u32(len as u32);
    }
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], UiDecodeError> {
        let end = self.pos.checked_add(len).ok_or(UiDecodeError)?;
        if end > self.bytes.len() {
            return Err(UiDecodeError);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, UiDecodeError> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, UiDecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(UiDecodeError),
        }
    }

    fn u32(&mut self) -> Result<u32, UiDecodeError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, UiDecodeError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn count(&mut self) -> Result<usize, UiDecodeError> {
        let count = self.u32()? as usize;
        if count > self.remaining() || count > 1_000_000 {
            return Err(UiDecodeError);
        }
        Ok(count)
    }

    fn str(&mut self) -> Result<String, UiDecodeError> {
        let len = self.u32()? as usize;
        if len > self.remaining() {
            return Err(UiDecodeError);
        }
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| UiDecodeError)
    }

    fn opt_str(&mut self) -> Result<Option<String>, UiDecodeError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.str()?)),
            _ => Err(UiDecodeError),
        }
    }

    fn finish(self) -> Result<(), UiDecodeError> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(UiDecodeError)
        }
    }
}

pub fn encode_ui_action(action: &UiAction) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.u32(UI_PROTOCOL_VERSION);
    enc.u8(action.kind as u8);
    enc.str(&action.text);
    enc.bytes
}

pub fn decode_ui_action(bytes: &[u8]) -> Result<UiAction, UiDecodeError> {
    let mut dec = Decoder::new(bytes);
    if dec.u32()? != UI_PROTOCOL_VERSION {
        return Err(UiDecodeError);
    }
    let kind = match dec.u8()? {
        0 => UiActionKind::Tick,
        1 => UiActionKind::Submit,
        2 => UiActionKind::Quit,
        3 => UiActionKind::SelectTab,
        _ => return Err(UiDecodeError),
    };
    let text = dec.str()?;
    dec.finish()?;
    Ok(UiAction { kind, text })
}

pub fn encode_ui_snapshot(snapshot: &UiSnapshot) -> Vec<u8> {
    let mut enc = Encoder::new();
    enc.u32(UI_PROTOCOL_VERSION);
    enc.str(&snapshot.plugins_dir);
    enc.str(&snapshot.data_dir);
    enc.u64(snapshot.session_id);

    enc.count(snapshot.commands.len());
    for cmd in &snapshot.commands {
        enc.str(&cmd.name);
        enc.str(&cmd.args);
        enc.str(&cmd.description);
    }

    enc.count(snapshot.provider_keys.len());
    for key in &snapshot.provider_keys {
        enc.str(&key.key);
        enc.str(&key.provider_id);
        enc.str(&key.display_name);
        enc.bool(key.configured);
    }

    enc.count(snapshot.files.len());
    for file in &snapshot.files {
        enc.str(&file.path);
        enc.str(&file.identity);
        enc.str(&file.version);
        enc.str(&file.description);
        enc.str(&file.hash);
        enc.str(&file.provided);
        enc.str(&file.requested);
        enc.u8(file.decision as u8);
        enc.bool(file.identity_disabled);
        enc.bool(file.active);
        enc.opt_str(file.load_error.as_deref());
    }

    enc.count(snapshot.invalid_files.len());
    for invalid in &snapshot.invalid_files {
        enc.str(&invalid.path);
        enc.str(&invalid.error);
    }

    enc.count(snapshot.active_without_file.len());
    for active in &snapshot.active_without_file {
        enc.str(&active.identity);
        enc.str(&active.version);
        enc.str(&active.source);
    }

    enc.count(snapshot.logs.len());
    for log in &snapshot.logs {
        enc.str(&log.plugin);
        enc.u32(log.level);
        enc.str(&log.message);
    }

    match &snapshot.consent {
        Some(card) => {
            enc.u8(1);
            enc.str(&card.identity);
            enc.str(&card.version);
            enc.str(&card.description);
            enc.str(&card.path);
            enc.str(&card.hash);
            enc.str(&card.provided);
            enc.str(&card.requested);
        }
        None => enc.u8(0),
    }

    match &snapshot.secret_prompt {
        Some(prompt) => {
            enc.u8(1);
            enc.str(&prompt.key);
            enc.str(&prompt.label);
        }
        None => enc.u8(0),
    }
    enc.bool(snapshot.key_picker_open);

    enc.count(snapshot.transcript.len());
    for entry in &snapshot.transcript {
        enc.u8(entry.kind as u8);
        enc.str(&entry.text);
    }

    enc.count(snapshot.tabs.len());
    for tab in &snapshot.tabs {
        enc.u64(tab.session_id);
        enc.str(&tab.title);
        enc.bool(tab.active);
        enc.bool(tab.busy);
    }
    enc.opt_str(snapshot.activity.as_deref());

    enc.bytes
}

pub fn decode_ui_snapshot(bytes: &[u8]) -> Result<UiSnapshot, UiDecodeError> {
    let mut dec = Decoder::new(bytes);
    if dec.u32()? != UI_PROTOCOL_VERSION {
        return Err(UiDecodeError);
    }
    let plugins_dir = dec.str()?;
    let data_dir = dec.str()?;
    let session_id = dec.u64()?;

    let command_count = dec.count()?;
    let mut commands = Vec::with_capacity(command_count);
    for _ in 0..command_count {
        commands.push(UiCommandInfo {
            name: dec.str()?,
            args: dec.str()?,
            description: dec.str()?,
        });
    }

    let provider_key_count = dec.count()?;
    let mut provider_keys = Vec::with_capacity(provider_key_count);
    for _ in 0..provider_key_count {
        provider_keys.push(UiProviderKeyInfo {
            key: dec.str()?,
            provider_id: dec.str()?,
            display_name: dec.str()?,
            configured: dec.bool()?,
        });
    }

    let file_count = dec.count()?;
    let mut files = Vec::with_capacity(file_count);
    for _ in 0..file_count {
        let path = dec.str()?;
        let identity = dec.str()?;
        let version = dec.str()?;
        let description = dec.str()?;
        let hash = dec.str()?;
        let provided = dec.str()?;
        let requested = dec.str()?;
        let decision = match dec.u8()? {
            0 => UiDecision::Pending,
            1 => UiDecision::Approved,
            2 => UiDecision::Denied,
            _ => return Err(UiDecodeError),
        };
        files.push(UiFileInfo {
            path,
            identity,
            version,
            description,
            hash,
            provided,
            requested,
            decision,
            identity_disabled: dec.bool()?,
            active: dec.bool()?,
            load_error: dec.opt_str()?,
        });
    }

    let invalid_count = dec.count()?;
    let mut invalid_files = Vec::with_capacity(invalid_count);
    for _ in 0..invalid_count {
        invalid_files.push(UiInvalidFileInfo {
            path: dec.str()?,
            error: dec.str()?,
        });
    }

    let active_count = dec.count()?;
    let mut active_without_file = Vec::with_capacity(active_count);
    for _ in 0..active_count {
        active_without_file.push(UiActivePluginInfo {
            identity: dec.str()?,
            version: dec.str()?,
            source: dec.str()?,
        });
    }

    let log_count = dec.count()?;
    let mut logs = Vec::with_capacity(log_count);
    for _ in 0..log_count {
        logs.push(UiLogInfo {
            plugin: dec.str()?,
            level: dec.u32()?,
            message: dec.str()?,
        });
    }

    let consent = match dec.u8()? {
        0 => None,
        1 => Some(UiConsentCard {
            identity: dec.str()?,
            version: dec.str()?,
            description: dec.str()?,
            path: dec.str()?,
            hash: dec.str()?,
            provided: dec.str()?,
            requested: dec.str()?,
        }),
        _ => return Err(UiDecodeError),
    };

    let secret_prompt = match dec.u8()? {
        0 => None,
        1 => Some(UiSecretPrompt {
            key: dec.str()?,
            label: dec.str()?,
        }),
        _ => return Err(UiDecodeError),
    };
    let key_picker_open = dec.bool()?;

    let transcript_count = dec.count()?;
    let mut transcript = Vec::with_capacity(transcript_count);
    for _ in 0..transcript_count {
        let kind = match dec.u8()? {
            0 => UiTranscriptKind::Info,
            1 => UiTranscriptKind::Error,
            2 => UiTranscriptKind::Command,
            3 => UiTranscriptKind::ChatUser,
            4 => UiTranscriptKind::ChatPlugin,
            5 => UiTranscriptKind::Consent,
            6 => UiTranscriptKind::Stats,
            _ => return Err(UiDecodeError),
        };
        transcript.push(UiTranscriptEntry {
            kind,
            text: dec.str()?,
        });
    }

    let tab_count = dec.count()?;
    let mut tabs = Vec::with_capacity(tab_count);
    for _ in 0..tab_count {
        tabs.push(UiTabInfo {
            session_id: dec.u64()?,
            title: dec.str()?,
            active: dec.bool()?,
            busy: dec.bool()?,
        });
    }
    let activity = dec.opt_str()?;

    dec.finish()?;
    Ok(UiSnapshot {
        plugins_dir,
        data_dir,
        session_id,
        commands,
        files,
        invalid_files,
        active_without_file,
        logs,
        consent,
        secret_prompt,
        provider_keys,
        key_picker_open,
        transcript,
        tabs,
        activity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> UiSnapshot {
        UiSnapshot {
            plugins_dir: "plugins".into(),
            data_dir: "microchat-data".into(),
            session_id: 7,
            commands: vec![UiCommandInfo {
                name: "/help".into(),
                args: String::new(),
                description: "show this help".into(),
            }],
            provider_keys: vec![UiProviderKeyInfo {
                key: "opencode-go".into(),
                provider_id: "opencode-go".into(),
                display_name: "OpenCode Go".into(),
                configured: true,
            }],
            files: vec![UiFileInfo {
                path: "plugins/libmicrochat_microtui.so".into(),
                identity: "microchat.microtui".into(),
                version: "0.1.0".into(),
                description: "Rich terminal interface".into(),
                hash: "abc123".into(),
                provided: "ui.shell".into(),
                requested: "(none)".into(),
                decision: UiDecision::Approved,
                identity_disabled: false,
                active: true,
                load_error: None,
            }],
            invalid_files: vec![UiInvalidFileInfo {
                path: "plugins/bad.so".into(),
                error: "invalid".into(),
            }],
            active_without_file: vec![UiActivePluginInfo {
                identity: "microchat.old".into(),
                version: "1.0.0".into(),
                source: "source file missing".into(),
            }],
            logs: vec![UiLogInfo {
                plugin: "microchat.microtui".into(),
                level: 1,
                message: "initialized".into(),
            }],
            consent: Some(UiConsentCard {
                identity: "microchat.pending".into(),
                version: "0.1.0".into(),
                description: "pending".into(),
                path: "plugins/pending.so".into(),
                hash: "def456".into(),
                provided: "chat.message".into(),
                requested: "model.call".into(),
            }),
            secret_prompt: Some(UiSecretPrompt {
                key: "demo".into(),
                label: "API key for demo".into(),
            }),
            key_picker_open: true,
            transcript: vec![
                UiTranscriptEntry::new(UiTranscriptKind::Info, "hello"),
                UiTranscriptEntry::new(UiTranscriptKind::ChatPlugin, "echo: hi"),
                UiTranscriptEntry::new(UiTranscriptKind::Stats, "echo · 1ms"),
            ],
            tabs: vec![
                UiTabInfo {
                    session_id: 7,
                    title: "Session 1".into(),
                    active: true,
                    busy: false,
                },
                UiTabInfo {
                    session_id: 8,
                    title: "Session 2".into(),
                    active: false,
                    busy: true,
                },
            ],
            activity: Some("Waiting for Demo".into()),
        }
    }

    #[test]
    fn action_round_trip() {
        for action in [
            UiAction::tick(),
            UiAction::submit("hello"),
            UiAction::quit(),
            UiAction::select_tab("42"),
        ] {
            assert_eq!(decode_ui_action(&encode_ui_action(&action)).unwrap(), action);
        }
    }

    #[test]
    fn snapshot_round_trip() {
        let snapshot = sample_snapshot();
        let encoded = encode_ui_snapshot(&snapshot);
        assert_eq!(decode_ui_snapshot(&encoded).unwrap(), snapshot);
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        assert!(decode_ui_action(&[]).is_err());
        let mut action = encode_ui_action(&UiAction::submit("hi"));
        action[4] = 99;
        assert!(decode_ui_action(&action).is_err());
        let snapshot = encode_ui_snapshot(&sample_snapshot());
        assert!(decode_ui_snapshot(&snapshot[..snapshot.len() - 1]).is_err());
        let mut trailing = snapshot;
        trailing.push(0);
        assert!(decode_ui_snapshot(&trailing).is_err());
    }
}
