//! Host plugin manager: discovery, snapshots, validation, consent records,
//! hot load/update, draining, disable/delete, and capability routing.

use microchat_api::{
    decode_provider, encode_provider, parse_metadata, ChatJobEvent, ProviderManifest, ABI_VERSION,
    CAP_CHAT_MESSAGE, CAP_LLM_PROVIDER, HOST_EVENT_CHAT_JOB, METHOD_CHAT_SEND, METHOD_CHAT_START,
    METHOD_PROVIDER_INFO, STATUS_UNSUPPORTED, Message, PluginMetadata, Role, Session,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::instance::{HostEvent, InstanceInfo, InvokeError, LogEntry, PluginInstance};
use crate::provider_broker::{ProviderBroker, ProviderRegistry};
use crate::runtime::{DefaultHostRuntime, HostRuntime};
use crate::sha256::sha256_hex;
use crate::state::{Decision, PersistedState};

pub struct ManagerConfig {
    pub plugins_dir: PathBuf,
    pub data_dir: PathBuf,
    pub stable_interval: Duration,
    pub stability_attempts: u32,
    pub max_plugin_bytes: u64,
    pub runtime: Option<Arc<dyn HostRuntime>>,
}

impl ManagerConfig {
    pub fn new(plugins_dir: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            plugins_dir: plugins_dir.into(),
            data_dir: data_dir.into(),
            stable_interval: Duration::from_millis(40),
            stability_attempts: 3,
            max_plugin_bytes: 64 * 1024 * 1024,
            runtime: None,
        }
    }

    pub fn with_runtime(mut self, runtime: Arc<dyn HostRuntime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_stable_interval(mut self, interval: Duration) -> Self {
        self.stable_interval = interval;
        self
    }

    pub fn with_stability_attempts(mut self, attempts: u32) -> Self {
        self.stability_attempts = attempts.max(1);
        self
    }
}

#[derive(Clone, Debug)]
pub enum ManagerError {
    MissingFile(String),
    UnknownHash(String),
    UnknownPlugin(String),
    UnknownSession(u64),
    LoadFailed(String),
    State(String),
    Io(String),
    ActiveCannotDeny(String),
    Invoke(InvokeError),
}

impl fmt::Display for ManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManagerError::MissingFile(m) => write!(f, "missing file: {m}"),
            ManagerError::UnknownHash(m) => write!(f, "unknown content hash: {m}"),
            ManagerError::UnknownPlugin(m) => write!(f, "unknown plugin: {m}"),
            ManagerError::UnknownSession(m) => write!(f, "unknown session: {m}"),
            ManagerError::LoadFailed(m) => write!(f, "plugin load failed: {m}"),
            ManagerError::State(m) => write!(f, "state error: {m}"),
            ManagerError::Io(m) => write!(f, "io error: {m}"),
            ManagerError::ActiveCannotDeny(m) => write!(f, "cannot deny active plugin: {m}"),
            ManagerError::Invoke(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ManagerError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsentStatus {
    Pending,
    Approved,
    Denied,
}

#[derive(Clone, Debug)]
pub struct PluginFileView {
    pub path: PathBuf,
    pub identity: String,
    pub version: String,
    pub description: String,
    pub hash: String,
    pub provided: u64,
    pub requested: u64,
    pub decision: ConsentStatus,
    pub identity_disabled: bool,
    pub active: bool,
    pub load_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct InvalidPluginFile {
    pub path: PathBuf,
    pub hash: Option<String>,
    pub size: u64,
    pub error: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceStatus {
    Present,
    Missing,
    Replaced,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderKeyInfo {
    pub secret_key: String,
    pub provider_id: String,
    pub display_name: String,
}

#[derive(Clone, Debug)]
pub struct ActivePluginView {
    pub identity: String,
    pub version: String,
    pub description: String,
    pub hash: String,
    pub path: PathBuf,
    pub provided: u64,
    pub requested: u64,
    pub source: SourceStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted(PathBuf),
    AlreadyMissing(PathBuf),
    SkippedReplaced {
        path: PathBuf,
        expected_hash: String,
        found_hash: String,
    },
    DeleteFailed {
        path: PathBuf,
        error: String,
    },
    NoSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsEvent {
    Added {
        path: PathBuf,
        hash: String,
    },
    Changed {
        path: PathBuf,
        old_hash: String,
        new_hash: String,
    },
    Removed {
        path: PathBuf,
    },
}

#[derive(Clone, Debug)]
pub struct RouteResult {
    pub plugin: String,
    pub version: String,
    pub result: Result<Vec<u8>, InvokeError>,
}

#[derive(Clone)]
struct FileRecord {
    path: PathBuf,
    hash: String,
    metadata: PluginMetadata,
    snapshot: Vec<u8>,
}

#[derive(Default)]
struct SessionState {
    next_session_id: u64,
    next_message_id: u64,
    sessions: BTreeMap<u64, Session>,
}

#[derive(Default)]
struct Inner {
    state: PersistedState,
    files: BTreeMap<PathBuf, FileRecord>,
    invalid: BTreeMap<PathBuf, InvalidPluginFile>,
    active: BTreeMap<String, Arc<PluginInstance>>,
    last_seen: BTreeMap<PathBuf, String>,
    load_errors: HashMap<String, String>,
}

/// Background plugin directory watcher. Drop it to stop watching.
pub struct ManagerWatcher {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ManagerWatcher {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct Manager {
    plugins_dir: PathBuf,
    data_dir: PathBuf,
    images_dir: PathBuf,
    stable_interval: Duration,
    stability_attempts: u32,
    max_plugin_bytes: u64,
    runtime: Arc<dyn HostRuntime>,
    provider_broker: Arc<ProviderRegistry>,
    logs: Arc<Mutex<Vec<LogEntry>>>,
    host_events: Arc<Mutex<Vec<HostEvent>>>,
    op_lock: Mutex<()>,
    inner: Mutex<Inner>,
    sessions: Mutex<SessionState>,
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Manager {
    pub fn new(config: ManagerConfig) -> Result<Self, ManagerError> {
        fs::create_dir_all(&config.data_dir)
            .map_err(|e| ManagerError::Io(format!("create data dir: {e}")))?;
        fs::create_dir_all(&config.plugins_dir)
            .map_err(|e| ManagerError::Io(format!("create plugins dir: {e}")))?;
        let images_dir = config.data_dir.join("images");
        fs::create_dir_all(&images_dir)
            .map_err(|e| ManagerError::Io(format!("create images dir: {e}")))?;
        let state = PersistedState::load(&config.data_dir)
            .map_err(|e| ManagerError::State(format!("load state: {e}")))?;
        let runtime = config
            .runtime
            .unwrap_or_else(|| Arc::new(DefaultHostRuntime::new()));
        Ok(Self {
            plugins_dir: config.plugins_dir,
            data_dir: config.data_dir,
            images_dir,
            stable_interval: config.stable_interval,
            stability_attempts: config.stability_attempts,
            max_plugin_bytes: config.max_plugin_bytes,
            runtime,
            provider_broker: Arc::new(ProviderRegistry::new()),
            logs: Arc::new(Mutex::new(Vec::new())),
            host_events: Arc::new(Mutex::new(Vec::new())),
            op_lock: Mutex::new(()),
            inner: Mutex::new(Inner {
                state,
                ..Default::default()
            }),
            sessions: Mutex::new(SessionState::default()),
        })
    }

    /// Starts a background scanner that polls for plugin changes and invokes
    /// `on_event` for each synthesized filesystem event. Approved updates are
    /// loaded by the scan itself. Dropping the returned watcher stops it.
    pub fn watch<F>(
        self: &Arc<Self>,
        interval: Duration,
        mut on_event: F,
    ) -> Result<ManagerWatcher, ManagerError>
    where
        F: FnMut(FsEvent) + Send + 'static,
    {
        let (stop, rx) = mpsc::channel::<()>();
        let weak: Weak<Manager> = Arc::downgrade(self);
        let interval = if interval.is_zero() {
            Duration::from_millis(1)
        } else {
            interval
        };
        let thread = thread::Builder::new()
            .name("microchat-watcher".into())
            .spawn(move || loop {
                match rx.recv_timeout(interval) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let Some(manager) = weak.upgrade() else {
                            break;
                        };
                        match manager.scan() {
                            Ok(events) => {
                                for event in events {
                                    let _ = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(|| on_event(event)),
                                    );
                                }
                            }
                            Err(error) => {
                                lock_unpoisoned(&manager.logs).push(LogEntry {
                                    plugin: "host".into(),
                                    level: 3,
                                    message: format!("watcher scan failed: {error}"),
                                });
                            }
                        }
                    }
                }
            })
            .map_err(|e| ManagerError::Io(format!("spawn plugin watcher: {e}")))?;
        Ok(ManagerWatcher {
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn logs(&self) -> Vec<LogEntry> {
        lock_unpoisoned(&self.logs).clone()
    }

    pub fn clear_logs(&self) {
        lock_unpoisoned(&self.logs).clear();
    }

    fn persist_locked(&self, inner: &Inner) -> Result<(), ManagerError> {
        inner
            .state
            .save(&self.data_dir)
            .map_err(|e| ManagerError::State(format!("save state: {e}")))
    }

    /// Scans the plugins directory for complete, stable native libraries.
    /// Metadata and capabilities are read from snapshot bytes without loading.
    /// Previously approved enabled plugins are hot-loaded or updated.
    pub fn scan(&self) -> Result<Vec<FsEvent>, ManagerError> {
        let _op = lock_unpoisoned(&self.op_lock);
        let paths = self.native_library_paths()?;
        let mut files: BTreeMap<PathBuf, FileRecord> = BTreeMap::new();
        let mut invalid: BTreeMap<PathBuf, InvalidPluginFile> = BTreeMap::new();
        let mut current_seen: BTreeMap<PathBuf, String> = BTreeMap::new();

        for path in paths {
            match self.snapshot_file(&path) {
                Ok(bytes) => {
                    let hash = sha256_hex(&bytes);
                    current_seen.insert(path.clone(), hash.clone());
                    match validate_snapshot(&bytes) {
                        Ok(metadata) => {
                            files.insert(
                                path.clone(),
                                FileRecord {
                                    path,
                                    hash,
                                    metadata,
                                    snapshot: bytes,
                                },
                            );
                        }
                        Err(error) => {
                            invalid.insert(
                                path.clone(),
                                InvalidPluginFile {
                                    path,
                                    hash: Some(hash),
                                    size: bytes.len() as u64,
                                    error,
                                },
                            );
                        }
                    }
                }
                Err(SnapshotError::Unstable) | Err(SnapshotError::Missing) => {}
                Err(SnapshotError::Empty) => {
                    let hash = sha256_hex(&[]);
                    current_seen.insert(path.clone(), hash.clone());
                    invalid.insert(
                        path.clone(),
                        InvalidPluginFile {
                            path,
                            hash: Some(hash),
                            size: 0,
                            error: "empty plugin file".into(),
                        },
                    );
                }
                Err(SnapshotError::TooLarge(size)) => {
                    invalid.insert(
                        path.clone(),
                        InvalidPluginFile {
                            path,
                            hash: None,
                            size,
                            error: format!(
                                "plugin file is {size} bytes, exceeding the {} byte limit",
                                self.max_plugin_bytes
                            ),
                        },
                    );
                }
                Err(SnapshotError::Io(error)) => {
                    invalid.insert(
                        path.clone(),
                        InvalidPluginFile {
                            path,
                            hash: None,
                            size: 0,
                            error,
                        },
                    );
                }
            }
        }

        let events = {
            let mut inner = lock_unpoisoned(&self.inner);
            let mut events = Vec::new();
            for (path, old_hash) in &inner.last_seen {
                if !current_seen.contains_key(path) {
                    events.push(FsEvent::Removed { path: path.clone() });
                }
                let _ = old_hash;
            }
            for (path, new_hash) in &current_seen {
                match inner.last_seen.get(path) {
                    None => events.push(FsEvent::Added {
                        path: path.clone(),
                        hash: new_hash.clone(),
                    }),
                    Some(old_hash) if old_hash != new_hash => events.push(FsEvent::Changed {
                        path: path.clone(),
                        old_hash: old_hash.clone(),
                        new_hash: new_hash.clone(),
                    }),
                    Some(_) => {}
                }
            }
            inner.files = files;
            inner.invalid = invalid;
            inner.last_seen = current_seen;
            let present_hashes: std::collections::HashSet<String> =
                inner.files.values().map(|f| f.hash.clone()).collect();
            inner
                .load_errors
                .retain(|hash, _| present_hashes.contains(hash));
            events
        };

        // Load approved/enabled plugins after discovery metadata is recorded.
        let candidates = {
            let inner = lock_unpoisoned(&self.inner);
            self.eligible_candidates(&inner, None)
        };
        for record in candidates {
            let _ = self.install_candidate(&record);
        }
        Ok(events)
    }

    fn native_library_paths(&self) -> Result<Vec<PathBuf>, ManagerError> {
        let dir = fs::read_dir(&self.plugins_dir)
            .map_err(|e| ManagerError::Io(format!("read plugins dir: {e}")))?;
        let ext = std::env::consts::DLL_EXTENSION;
        let mut paths = Vec::new();
        for entry in dir {
            let entry = entry.map_err(|e| ManagerError::Io(format!("read dir entry: {e}")))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some(ext) {
                continue;
            }
            paths.push(path);
        }
        paths.sort();
        Ok(paths)
    }

    fn snapshot_file(&self, path: &Path) -> Result<Vec<u8>, SnapshotError> {
        let attempts = self.stability_attempts.max(1);
        for attempt in 0..attempts {
            let meta1 = match fs::metadata(path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SnapshotError::Missing)
                }
                Err(e) => return Err(SnapshotError::Io(format!("stat {}: {e}", path.display()))),
            };
            if !meta1.is_file() {
                return Err(SnapshotError::Missing);
            }
            if meta1.len() == 0 {
                return Err(SnapshotError::Empty);
            }
            if meta1.len() > self.max_plugin_bytes {
                return Err(SnapshotError::TooLarge(meta1.len()));
            }
            if !self.stable_interval.is_zero() {
                std::thread::sleep(self.stable_interval);
            }
            let meta2 = match fs::metadata(path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SnapshotError::Missing)
                }
                Err(e) => return Err(SnapshotError::Io(format!("stat {}: {e}", path.display()))),
            };
            let same = meta1.len() == meta2.len()
                && meta1.modified().ok() == meta2.modified().ok();
            if !same || meta2.len() > self.max_plugin_bytes {
                if attempt + 1 < attempts {
                    continue;
                }
                return Err(if meta2.len() > self.max_plugin_bytes {
                    SnapshotError::TooLarge(meta2.len())
                } else {
                    SnapshotError::Unstable
                });
            }
            let bytes = match fs::read(path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SnapshotError::Missing)
                }
                Err(e) => return Err(SnapshotError::Io(format!("read {}: {e}", path.display()))),
            };
            if bytes.len() as u64 != meta2.len() {
                if attempt + 1 < attempts {
                    continue;
                }
                return Err(SnapshotError::Unstable);
            }
            return Ok(bytes);
        }
        Err(SnapshotError::Unstable)
    }

    fn eligible_candidates(&self, inner: &Inner, only_identity: Option<&str>) -> Vec<FileRecord> {
        let mut out = Vec::new();
        let mut handled = std::collections::HashSet::new();
        for record in inner.files.values() {
            let identity = &record.metadata.name;
            if let Some(only) = only_identity {
                if identity != only {
                    continue;
                }
            }
            if inner.state.disabled.contains(identity) {
                continue;
            }
            if inner.state.decisions.get(&record.hash) != Some(&Decision::Approved) {
                continue;
            }
            if handled.contains(identity) {
                continue;
            }
            if let Some(active) = inner.active.get(identity) {
                if active.info.hash == record.hash {
                    handled.insert(identity.clone());
                    continue;
                }
            }
            handled.insert(identity.clone());
            out.push(record.clone());
        }
        out
    }

    fn refresh_provider_registry(&self, inner: &Inner) {
        let providers: Vec<&Arc<PluginInstance>> = inner
            .active
            .values()
            .filter(|instance| instance.info.provided & CAP_LLM_PROVIDER != 0)
            .collect();
        self.provider_broker.update(providers);
    }

    fn install_candidate(&self, record: &FileRecord) -> Result<(), String> {
        let info = InstanceInfo {
            identity: record.metadata.name.clone(),
            version: record.metadata.version.clone(),
            description: record.metadata.description.clone(),
            hash: record.hash.clone(),
            source_path: record.path.clone(),
            provided: record.metadata.provided_capabilities,
            requested: record.metadata.requested_permissions,
        };
        let old = {
            let inner = lock_unpoisoned(&self.inner);
            inner.active.get(&info.identity).cloned()
        };
        if let Some(old) = &old {
            if old.info.hash == record.hash {
                return Ok(());
            }
        }
        let new_instance = match PluginInstance::load(
            info.clone(),
            &record.snapshot,
            &self.images_dir,
            self.runtime.clone(),
            self.provider_broker.clone(),
            self.data_dir.clone(),
            self.logs.clone(),
            self.host_events.clone(),
        ) {
            Ok(inst) => inst,
            Err(error) => {
                let mut inner = lock_unpoisoned(&self.inner);
                inner.load_errors.insert(record.hash.clone(), error.clone());
                return Err(error);
            }
        };
        let replaced = {
            let mut inner = lock_unpoisoned(&self.inner);
            if inner.state.disabled.contains(&info.identity) {
                drop(inner);
                new_instance.shutdown();
                return Ok(());
            }
            inner.load_errors.remove(&record.hash);
            let replaced = inner.active.insert(info.identity.clone(), new_instance);
            self.refresh_provider_registry(&inner);
            replaced
        };
        if let Some(old) = replaced {
            if old.info.hash != record.hash {
                old.drain_graceful();
                old.shutdown();
            }
        }
        Ok(())
    }

    pub fn plugin_files(&self) -> Vec<PluginFileView> {
        let inner = lock_unpoisoned(&self.inner);
        inner
            .files
            .values()
            .map(|record| {
                let identity = &record.metadata.name;
                let decision = match inner.state.decisions.get(&record.hash) {
                    Some(Decision::Approved) => ConsentStatus::Approved,
                    Some(Decision::Denied) => ConsentStatus::Denied,
                    None => ConsentStatus::Pending,
                };
                let active = inner
                    .active
                    .get(identity)
                    .map(|i| i.info.hash == record.hash)
                    .unwrap_or(false);
                PluginFileView {
                    path: record.path.clone(),
                    identity: identity.clone(),
                    version: record.metadata.version.clone(),
                    description: record.metadata.description.clone(),
                    hash: record.hash.clone(),
                    provided: record.metadata.provided_capabilities,
                    requested: record.metadata.requested_permissions,
                    decision,
                    identity_disabled: inner.state.disabled.contains(identity),
                    active,
                    load_error: inner.load_errors.get(&record.hash).cloned(),
                }
            })
            .collect()
    }

    pub fn invalid_files(&self) -> Vec<InvalidPluginFile> {
        lock_unpoisoned(&self.inner)
            .invalid
            .values()
            .cloned()
            .collect()
    }

    pub fn active_plugins(&self) -> Vec<ActivePluginView> {
        let inner = lock_unpoisoned(&self.inner);
        inner
            .active
            .values()
            .map(|inst| {
                let info = &inst.info;
                let source = if let Some(file) = inner.files.get(&info.source_path) {
                    if file.hash == info.hash {
                        SourceStatus::Present
                    } else {
                        SourceStatus::Replaced
                    }
                } else if !info.source_path.exists() {
                    SourceStatus::Missing
                } else {
                    SourceStatus::Replaced
                };
                ActivePluginView {
                    identity: info.identity.clone(),
                    version: info.version.clone(),
                    description: info.description.clone(),
                    hash: info.hash.clone(),
                    path: info.source_path.clone(),
                    provided: info.provided,
                    requested: info.requested,
                    source,
                }
            })
            .collect()
    }

    pub fn pending_consent(&self) -> Vec<PluginFileView> {
        self.plugin_files()
            .into_iter()
            .filter(|v| v.decision == ConsentStatus::Pending)
            .collect()
    }

    pub fn accept_hash(&self, hash: &str) -> Result<(), ManagerError> {
        let _op = lock_unpoisoned(&self.op_lock);
        let (record, disabled, already_active) = {
            let mut inner = lock_unpoisoned(&self.inner);
            let record = inner
                .files
                .values()
                .find(|f| f.hash == hash)
                .cloned()
                .ok_or_else(|| ManagerError::UnknownHash(hash.to_string()))?;
            let identity = record.metadata.name.clone();
            let disabled = inner.state.disabled.contains(&identity);
            let added_enabled = !disabled && inner.state.enabled.insert(identity.clone());
            let previous = inner.state.decisions.insert(
                hash.to_string(),
                Decision::Approved,
            );
            if let Err(e) = self.persist_locked(&inner) {
                match previous {
                    Some(prev) => {
                        inner.state.decisions.insert(hash.to_string(), prev);
                    }
                    None => {
                        inner.state.decisions.remove(hash);
                    }
                }
                if added_enabled {
                    inner.state.enabled.remove(&identity);
                }
                return Err(e);
            }
            inner.load_errors.remove(hash);
            let already_active = inner
                .active
                .get(&identity)
                .map(|i| i.info.hash == hash)
                .unwrap_or(false);
            (record, disabled, already_active)
        };
        if disabled || already_active {
            return Ok(());
        }
        self.install_candidate(&record)
            .map_err(ManagerError::LoadFailed)
    }

    pub fn deny_hash(&self, hash: &str) -> Result<(), ManagerError> {
        let _op = lock_unpoisoned(&self.op_lock);
        let mut inner = lock_unpoisoned(&self.inner);
        let record = inner
            .files
            .values()
            .find(|f| f.hash == hash)
            .cloned()
            .ok_or_else(|| ManagerError::UnknownHash(hash.to_string()))?;
        if let Some(active) = inner.active.get(&record.metadata.name) {
            if active.info.hash == hash {
                return Err(ManagerError::ActiveCannotDeny(format!(
                    "{} {} is active; disable it first",
                    record.metadata.name, record.metadata.version
                )));
            }
        }
        let previous = inner
            .state
            .decisions
            .insert(hash.to_string(), Decision::Denied);
        if let Err(e) = self.persist_locked(&inner) {
            match previous {
                Some(prev) => {
                    inner.state.decisions.insert(hash.to_string(), prev);
                }
                None => {
                    inner.state.decisions.remove(hash);
                }
            }
            return Err(e);
        }
        inner.load_errors.remove(hash);
        Ok(())
    }

    pub fn enable_identity(&self, identity: &str) -> Result<(), ManagerError> {
        let _op = lock_unpoisoned(&self.op_lock);
        {
            let mut inner = lock_unpoisoned(&self.inner);
            let removed_disabled = inner.state.disabled.remove(identity);
            let added_enabled = inner.state.enabled.insert(identity.to_string());
            if removed_disabled || added_enabled {
                if let Err(e) = self.persist_locked(&inner) {
                    if removed_disabled {
                        inner.state.disabled.insert(identity.to_string());
                    }
                    if added_enabled {
                        inner.state.enabled.remove(identity);
                    }
                    return Err(e);
                }
            }
        }
        let candidate = {
            let inner = lock_unpoisoned(&self.inner);
            self.eligible_candidates(&inner, Some(identity))
                .into_iter()
                .next()
        };
        if let Some(record) = candidate {
            self.install_candidate(&record)
                .map_err(ManagerError::LoadFailed)?;
        }
        Ok(())
    }

    pub fn disable_identity(&self, identity: &str) -> Result<(), ManagerError> {
        let _op = lock_unpoisoned(&self.op_lock);
        let old = {
            let mut inner = lock_unpoisoned(&self.inner);
            let added_disabled = inner.state.disabled.insert(identity.to_string());
            let removed_enabled = inner.state.enabled.remove(identity);
            if added_disabled || removed_enabled {
                if let Err(e) = self.persist_locked(&inner) {
                    if added_disabled {
                        inner.state.disabled.remove(identity);
                    }
                    if removed_enabled {
                        inner.state.enabled.insert(identity.to_string());
                    }
                    return Err(e);
                }
            }
            let removed = inner.active.remove(identity);
            if removed.is_some() {
                self.refresh_provider_registry(&inner);
            }
            removed
        };
        if let Some(old) = old {
            old.cancel_and_drain();
            old.shutdown();
        }
        Ok(())
    }

    /// Disables the plugin (persisted, cancelled, drained, unloaded), then
    /// deletes its source file only if the file still contains the exact hash
    /// of the version being disabled.
    pub fn disable_and_delete(&self, identity: &str) -> Result<DeleteOutcome, ManagerError> {
        let _op = lock_unpoisoned(&self.op_lock);
        let (old, target) = {
            let mut inner = lock_unpoisoned(&self.inner);
            let active_target = inner
                .active
                .get(identity)
                .map(|inst| (inst.info.source_path.clone(), inst.info.hash.clone()));
            let file_target = inner
                .files
                .values()
                .find(|f| f.metadata.name == identity)
                .map(|f| (f.path.clone(), f.hash.clone()));
            let target = active_target.or(file_target);
            let added_disabled = inner.state.disabled.insert(identity.to_string());
            let removed_enabled = inner.state.enabled.remove(identity);
            if added_disabled || removed_enabled {
                if let Err(e) = self.persist_locked(&inner) {
                    if added_disabled {
                        inner.state.disabled.remove(identity);
                    }
                    if removed_enabled {
                        inner.state.enabled.insert(identity.to_string());
                    }
                    return Err(e);
                }
            }
            let old = inner.active.remove(identity);
            if old.is_some() {
                self.refresh_provider_registry(&inner);
            }
            (old, target)
        };
        if let Some(old) = old {
            old.cancel_and_drain();
            old.shutdown();
        }
        let Some((path, expected_hash)) = target else {
            return Ok(DeleteOutcome::NoSource);
        };
        match fs::read(&path) {
            Ok(bytes) => {
                let found_hash = sha256_hex(&bytes);
                if found_hash != expected_hash {
                    return Ok(DeleteOutcome::SkippedReplaced {
                        path,
                        expected_hash,
                        found_hash,
                    });
                }
                match fs::remove_file(&path) {
                    Ok(()) => {
                        let mut inner = lock_unpoisoned(&self.inner);
                        inner.files.remove(&path);
                        inner.invalid.remove(&path);
                        inner.last_seen.remove(&path);
                        inner.load_errors.remove(&expected_hash);
                        Ok(DeleteOutcome::Deleted(path))
                    }
                    Err(e) => Ok(DeleteOutcome::DeleteFailed {
                        path,
                        error: e.to_string(),
                    }),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut inner = lock_unpoisoned(&self.inner);
                inner.files.remove(&path);
                inner.invalid.remove(&path);
                inner.last_seen.remove(&path);
                Ok(DeleteOutcome::AlreadyMissing(path))
            }
            Err(e) => Ok(DeleteOutcome::DeleteFailed {
                path,
                error: e.to_string(),
            }),
        }
    }

    fn active_instances_with(&self, capability: u64) -> Vec<Arc<PluginInstance>> {
        let inner = lock_unpoisoned(&self.inner);
        let mut instances: Vec<_> = inner
            .active
            .values()
            .filter(|i| i.info.provided & capability != 0)
            .cloned()
            .collect();
        instances.sort_by(|a, b| a.info.identity.cmp(&b.info.identity));
        instances
    }

    pub fn create_session(&self, title: impl Into<String>) -> u64 {
        let mut state = lock_unpoisoned(&self.sessions);
        let mut id = state.next_session_id.wrapping_add(1).max(1);
        while state.sessions.contains_key(&id) {
            id = id.wrapping_add(1).max(1);
        }
        state.next_session_id = id;
        state.sessions.insert(
            id,
            Session {
                id,
                title: title.into(),
                messages: Vec::new(),
            },
        );
        id
    }

    pub fn sessions(&self) -> Vec<Session> {
        lock_unpoisoned(&self.sessions).sessions.values().cloned().collect()
    }

    pub fn session(&self, session_id: u64) -> Option<Session> {
        lock_unpoisoned(&self.sessions)
            .sessions
            .get(&session_id)
            .cloned()
    }

    /// Routes a capability invocation to every enabled plugin instance that
    /// registered the capability. Invocation runs outside manager locks so
    /// concurrent disable/update can cancel or drain it cooperatively.
    pub fn route_capability(
        &self,
        capability: u64,
        method: u32,
        payload: &[u8],
    ) -> Vec<RouteResult> {
        self.route_capability_with_context(capability, method, payload, 0, 0)
    }

    pub fn route_capability_with_context(
        &self,
        capability: u64,
        method: u32,
        payload: &[u8],
        session_id: u64,
        message_id: u64,
    ) -> Vec<RouteResult> {
        self.active_instances_with(capability)
            .into_iter()
            .map(|inst| {
                let plugin = inst.info.identity.clone();
                let version = inst.info.version.clone();
                let result = inst.invoke(capability, method, payload, session_id, message_id);
                RouteResult {
                    plugin,
                    version,
                    result,
                }
            })
            .collect()
    }

    /// Lists secret key names declared by active provider plugins. Key values
    /// are never read here; callers pair this with the secret store listing.
    pub fn provider_keys(&self) -> Vec<ProviderKeyInfo> {
        let broker = self.provider_broker.clone();
        let cancel = AtomicBool::new(false);
        let Ok(entries) = broker.list() else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        for entry in entries {
            let Ok(bytes) = broker.call(&entry.identity, METHOD_PROVIDER_INFO, &[], &cancel) else {
                continue;
            };
            let Ok(manifest) = decode_provider::<ProviderManifest>(&bytes) else {
                continue;
            };
            if manifest.secret_key.is_empty()
                || keys
                    .iter()
                    .any(|key: &ProviderKeyInfo| key.secret_key == manifest.secret_key)
            {
                continue;
            }
            keys.push(ProviderKeyInfo {
                secret_key: manifest.secret_key,
                provider_id: manifest.id,
                display_name: manifest.display_name,
            });
        }
        keys.sort_by(|a, b| a.secret_key.cmp(&b.secret_key));
        keys
    }

    pub fn chat_send(&self, message: &str) -> Vec<RouteResult> {
        self.route_capability(CAP_CHAT_MESSAGE, METHOD_CHAT_SEND, message.as_bytes())
    }

    /// Returns and clears queued host events posted by plugins or fallback
    /// chat workers. Non-blocking and only called by host loops.
    pub fn drain_host_events(&self) -> Vec<HostEvent> {
        std::mem::take(&mut *lock_unpoisoned(&self.host_events))
    }

    fn push_chat_event(
        events: &Arc<Mutex<Vec<HostEvent>>>,
        plugin: &str,
        version: &str,
        event: &ChatJobEvent,
    ) {
        if let Ok(payload) = encode_provider(event) {
            lock_unpoisoned(events).push(HostEvent {
                plugin: plugin.to_string(),
                version: version.to_string(),
                kind: HOST_EVENT_CHAT_JOB,
                payload,
            });
        }
    }

    pub fn append_assistant_message(&self, session_id: u64, content: &str) -> bool {
        let mut state = lock_unpoisoned(&self.sessions);
        if !state.sessions.contains_key(&session_id) {
            return false;
        }
        state.next_message_id = state.next_message_id.wrapping_add(1).max(1);
        let id = state.next_message_id;
        if let Some(session) = state.sessions.get_mut(&session_id) {
            session.messages.push(Message {
                id,
                session_id,
                role: Role::Assistant,
                content: content.to_string(),
            });
        }
        true
    }

    /// Starts a prompt for a session. Chat plugins that support
    /// `METHOD_CHAT_START` run it asynchronously and report progress/result
    /// events; others fall back to a host worker thread so the UI never
    /// blocks. Returns the user message id and number of dispatched plugins.
    pub fn start_session_message(
        &self,
        session_id: u64,
        content: &str,
    ) -> Result<(u64, usize), ManagerError> {
        let message_id = {
            let mut state = lock_unpoisoned(&self.sessions);
            if !state.sessions.contains_key(&session_id) {
                return Err(ManagerError::UnknownSession(session_id));
            }
            state.next_message_id = state.next_message_id.wrapping_add(1).max(1);
            let id = state.next_message_id;
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.messages.push(Message {
                    id,
                    session_id,
                    role: Role::User,
                    content: content.to_string(),
                });
            }
            id
        };
        let instances = self.active_instances_with(CAP_CHAT_MESSAGE);
        let mut dispatched = 0usize;
        for inst in instances {
            let plugin = inst.info.identity.clone();
            let version = inst.info.version.clone();
            match inst.invoke(
                CAP_CHAT_MESSAGE,
                METHOD_CHAT_START,
                content.as_bytes(),
                session_id,
                message_id,
            ) {
                Ok(_job) => dispatched += 1,
                Err(error) if error.status == STATUS_UNSUPPORTED => {
                    dispatched += 1;
                    let events = self.host_events.clone();
                    let payload = content.as_bytes().to_vec();
                    let worker_plugin = plugin.clone();
                    let worker_version = version.clone();
                    let spawned = thread::Builder::new()
                        .name("microchat-chat-send".into())
                        .spawn(move || {
                            let event = match inst.invoke(
                                CAP_CHAT_MESSAGE,
                                METHOD_CHAT_SEND,
                                &payload,
                                session_id,
                                message_id,
                            ) {
                                Ok(bytes) => ChatJobEvent {
                                    job_id: 0,
                                    session_id,
                                    message_id,
                                    stage: String::new(),
                                    done: true,
                                    ok: true,
                                    reply: String::from_utf8_lossy(&bytes).into_owned(),
                                    error: String::new(),
                                    stats: None,
                                },
                                Err(error) => ChatJobEvent {
                                    job_id: 0,
                                    session_id,
                                    message_id,
                                    stage: String::new(),
                                    done: true,
                                    ok: false,
                                    reply: String::new(),
                                    error: error.to_string(),
                                    stats: None,
                                },
                            };
                            Self::push_chat_event(&events, &worker_plugin, &worker_version, &event);
                        });
                    if spawned.is_err() {
                        let event = ChatJobEvent {
                            job_id: 0,
                            session_id,
                            message_id,
                            stage: String::new(),
                            done: true,
                            ok: false,
                            reply: String::new(),
                            error: "failed to start chat worker".into(),
                            stats: None,
                        };
                        Self::push_chat_event(&self.host_events, &plugin, &version, &event);
                    }
                }
                Err(error) => {
                    dispatched += 1;
                    let event = ChatJobEvent {
                        job_id: 0,
                        session_id,
                        message_id,
                        stage: String::new(),
                        done: true,
                        ok: false,
                        reply: String::new(),
                        error: error.to_string(),
                        stats: None,
                    };
                    Self::push_chat_event(&self.host_events, &plugin, &version, &event);
                }
            }
        }
        Ok((message_id, dispatched))
    }

    pub fn send_session_message(
        &self,
        session_id: u64,
        content: &str,
    ) -> Result<Vec<RouteResult>, ManagerError> {
        let message_id = {
            let mut state = lock_unpoisoned(&self.sessions);
            if !state.sessions.contains_key(&session_id) {
                return Err(ManagerError::UnknownSession(session_id));
            }
            state.next_message_id = state.next_message_id.wrapping_add(1).max(1);
            let id = state.next_message_id;
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.messages.push(Message {
                    id,
                    session_id,
                    role: Role::User,
                    content: content.to_string(),
                });
            }
            id
        };
        let results = self.route_capability_with_context(
            CAP_CHAT_MESSAGE,
            METHOD_CHAT_SEND,
            content.as_bytes(),
            session_id,
            message_id,
        );
        {
            let mut state = lock_unpoisoned(&self.sessions);
            for result in &results {
                if let Ok(bytes) = &result.result {
                    state.next_message_id = state.next_message_id.wrapping_add(1).max(1);
                    let id = state.next_message_id;
                    if let Some(session) = state.sessions.get_mut(&session_id) {
                        session.messages.push(Message {
                            id,
                            session_id,
                            role: Role::Assistant,
                            content: String::from_utf8_lossy(bytes).into_owned(),
                        });
                    }
                }
            }
        }
        Ok(results)
    }

    pub fn invoke_identity(
        &self,
        identity: &str,
        capability: u64,
        method: u32,
        payload: &[u8],
    ) -> Result<Vec<u8>, ManagerError> {
        let inst = {
            let inner = lock_unpoisoned(&self.inner);
            inner
                .active
                .get(identity)
                .cloned()
                .ok_or_else(|| ManagerError::UnknownPlugin(identity.to_string()))?
        };
        inst.invoke(capability, method, payload, 0, 0)
            .map_err(ManagerError::Invoke)
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let active: Vec<Arc<PluginInstance>> = {
            let mut inner = lock_unpoisoned(&self.inner);
            let active = std::mem::take(&mut inner.active).into_values().collect();
            self.provider_broker.clear();
            active
        };
        for inst in active {
            inst.cancel_and_drain();
            inst.shutdown();
        }
    }
}

enum SnapshotError {
    Missing,
    Empty,
    TooLarge(u64),
    Unstable,
    Io(String),
}

fn validate_snapshot(bytes: &[u8]) -> Result<PluginMetadata, String> {
    validate_native_header(bytes)?;
    parse_metadata(bytes).map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
fn validate_native_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 64 {
        return Err("file is too small to be a native Linux shared library".into());
    }
    if &bytes[0..4] != b"\x7fELF" {
        return Err("not a native Linux ELF binary".into());
    }
    let expected_class = if std::mem::size_of::<usize>() == 8 { 2 } else { 1 };
    if bytes[4] != expected_class {
        return Err(format!(
            "ELF class {} does not match host pointer width",
            bytes[4]
        ));
    }
    if bytes[5] != 1 {
        return Err("unsupported non-little-endian ELF binary".into());
    }
    if bytes[6] != 1 {
        return Err("unsupported ELF version".into());
    }
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    if e_type != 3 {
        return Err(format!(
            "ELF file type {e_type} is not a shared library (expected ET_DYN)"
        ));
    }
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    let expected = match std::env::consts::ARCH {
        "x86_64" => 62u16,
        "aarch64" => 183,
        "x86" => 3,
        "arm" => 40,
        "riscv64" => 243,
        "powerpc64" => 21,
        other => {
            return Err(format!(
                "unsupported host architecture {other} for plugin validation"
            ))
        }
    };
    if e_machine != expected {
        return Err(format!(
            "ELF architecture {e_machine} does not match host architecture ({expected})"
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn validate_native_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 4 {
        return Err("file is too small to be a native library".into());
    }
    let magic = &bytes[0..4];
    if magic == b"\xcf\xfa\xed\xfe"
        || magic == b"\xca\xfe\xba\xbe"
        || magic == b"\xfe\xed\xfa\xcf"
    {
        Ok(())
    } else {
        Err("not a native Mach-O binary".into())
    }
}

#[cfg(target_os = "windows")]
fn validate_native_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 64 {
        return Err("file is too small to be a native Windows DLL".into());
    }
    if &bytes[0..2] != b"MZ" {
        return Err("not a native Windows PE binary".into());
    }
    let e_lfanew = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
    let Some(pe_end) = e_lfanew.checked_add(24) else {
        return Err("not a native Windows PE binary: invalid PE header offset".into());
    };
    if pe_end > bytes.len() {
        return Err("not a native Windows PE binary: PE header is out of bounds".into());
    }
    if &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return Err("not a native Windows PE binary: missing PE signature".into());
    }
    let machine = u16::from_le_bytes([bytes[e_lfanew + 4], bytes[e_lfanew + 5]]);
    let expected = match std::env::consts::ARCH {
        "x86_64" => 0x8664u16,
        "aarch64" => 0xaa64,
        "x86" => 0x014c,
        "arm" => 0x01c0,
        other => {
            return Err(format!(
                "unsupported host architecture {other} for native Windows PE plugin validation"
            ))
        }
    };
    if machine != expected {
        return Err(format!(
            "PE architecture {machine:#06x} does not match host architecture ({expected:#06x})"
        ));
    }
    let characteristics = u16::from_le_bytes([bytes[e_lfanew + 22], bytes[e_lfanew + 23]]);
    if characteristics & 0x2000 == 0 {
        return Err("not a native Windows PE DLL: missing DLL characteristic".into());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn validate_native_header(_bytes: &[u8]) -> Result<(), String> {
    Ok(())
}

/// Exposes the host ABI version to callers/tests.
pub const HOST_ABI_VERSION: u32 = ABI_VERSION;
