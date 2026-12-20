//! One loaded plugin instance: library image, entry-point tracking, host
//! callback table, cooperative cancellation, draining, and unloading.

use microchat_api::{
    decode_parts, encode_provider, required_permission_for_host_cap, status_name,
    HostApi, HostPollOut, InvocationHeader, PluginInvokeRequest, PluginInvokeResponse, ABI_VERSION,
    HOST_CAP_PROVIDER, MAX_INPUT_BYTES, MAX_RESPONSE_BYTES, STATUS_CANCELLED,
    STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND, STATUS_OK, STATUS_PANIC, STATUS_PERMISSION_DENIED,
    STATUS_PENDING, STATUS_UNSUPPORTED,
};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::loader::{EntryPoints, NativeLibrary};
use crate::provider_broker::ProviderBroker;
use crate::runtime::{HostRuntime, RuntimeError, RuntimeRequest};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceInfo {
    pub identity: String,
    pub version: String,
    pub description: String,
    pub hash: String,
    pub source_path: PathBuf,
    pub provided: u64,
    pub requested: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub plugin: String,
    pub level: u32,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct HostEvent {
    pub plugin: String,
    pub version: String,
    pub kind: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct InvokeError {
    pub status: i32,
    pub message: String,
}

impl InvokeError {
    pub fn new(status: i32, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl fmt::Display for InvokeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "{}", status_name(self.status))
        } else {
            write!(f, "{}: {}", status_name(self.status), self.message)
        }
    }
}

impl std::error::Error for InvokeError {}

pub(crate) struct InstanceState {
    pub accepting: bool,
    pub inflight: usize,
    pub calls: HashMap<u64, Arc<AtomicBool>>,
}

struct HostCallSlot {
    cancel: Arc<AtomicBool>,
    outcome: Arc<Mutex<Option<Result<Vec<u8>, RuntimeError>>>>,
}

struct HostCallTable {
    next_handle: u64,
    calls: HashMap<u64, HostCallSlot>,
}

const HOST_CONTEXT_MAGIC: u64 = 0x4d49_4352_4f48_4f53; // "MICROHOS"

struct HostContext {
    magic: u64,
    api: HostApi,
    identity: String,
    requested: u64,
    runtime: Arc<dyn HostRuntime>,
    provider_broker: Arc<dyn ProviderBroker>,
    data_dir: PathBuf,
    instance_state: Arc<Mutex<InstanceState>>,
    host_calls: Mutex<HostCallTable>,
    logs: Arc<Mutex<Vec<LogEntry>>>,
    events: Arc<Mutex<Vec<HostEvent>>>,
    version: String,
}

// The context is shared with validated host callbacks from the plugin. All
// mutable state is behind mutexes and the contexts live until after unload.
unsafe impl Send for HostContext {}
unsafe impl Sync for HostContext {}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn ctx_from<'a>(ptr: *mut c_void) -> Option<&'a HostContext> {
    if ptr.is_null() {
        return None;
    }
    let ctx = unsafe { &*(ptr as *const HostContext) };
    if ctx.magic != HOST_CONTEXT_MAGIC {
        return None;
    }
    Some(ctx)
}

extern "C" fn host_log(ctx_ptr: *mut c_void, level: u32, ptr: *const u8, len: usize) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(ctx) = ctx_from(ctx_ptr) else {
            return;
        };
        if len > 1024 * 1024 || (len > 0 && ptr.is_null()) {
            return;
        }
        let bytes = if len == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }
        };
        let message = String::from_utf8_lossy(bytes).into_owned();
        lock_unpoisoned(&ctx.logs).push(LogEntry {
            plugin: ctx.identity.clone(),
            level,
            message,
        });
    }));
}

extern "C" fn host_call_start(
    ctx_ptr: *mut c_void,
    capability: u32,
    ptr: *const u8,
    len: usize,
    out_handle: *mut u64,
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if out_handle.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        unsafe {
            *out_handle = 0;
        }
        let Some(ctx) = ctx_from(ctx_ptr) else {
            return STATUS_INVALID_ARGUMENT;
        };
        if len > MAX_INPUT_BYTES || (len > 0 && ptr.is_null()) {
            return STATUS_INVALID_ARGUMENT;
        }
        let Some(required) = required_permission_for_host_cap(capability) else {
            return STATUS_UNSUPPORTED;
        };
        if ctx.requested & required == 0 {
            lock_unpoisoned(&ctx.logs).push(LogEntry {
                plugin: ctx.identity.clone(),
                level: 3,
                message: format!(
                    "host capability {} denied: permission {:?} not requested",
                    microchat_api::host_capability_name(capability),
                    microchat_api::permission_name(required)
                ),
            });
            return STATUS_PERMISSION_DENIED;
        }
        let payload = if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome: Arc<Mutex<Option<Result<Vec<u8>, RuntimeError>>>> =
            Arc::new(Mutex::new(None));
        let handle = {
            let mut table = lock_unpoisoned(&ctx.host_calls);
            let mut handle = table.next_handle.wrapping_add(1).max(1);
            while table.calls.contains_key(&handle) {
                handle = handle.wrapping_add(1).max(1);
            }
            table.next_handle = handle;
            table.calls.insert(
                handle,
                HostCallSlot {
                    cancel: cancel.clone(),
                    outcome: outcome.clone(),
                },
            );
            handle
        };
        let runtime = ctx.runtime.clone();
        let provider_broker = ctx.provider_broker.clone();
        let identity = ctx.identity.clone();
        let data_dir = ctx.data_dir.clone();
        let spawn_result = thread::Builder::new()
            .name("microchat-host-call".into())
            .spawn(move || {
                let result = if cancel.load(Ordering::SeqCst) {
                    Err(RuntimeError::Cancelled)
                } else if capability == HOST_CAP_PROVIDER {
                    dispatch_provider_request(&provider_broker, &payload, &cancel)
                } else {
                    runtime.call(RuntimeRequest {
                        plugin_identity: &identity,
                        data_dir: &data_dir,
                        capability,
                        payload: &payload,
                        cancel: &cancel,
                    })
                };
                let result = if cancel.load(Ordering::SeqCst) {
                    Err(RuntimeError::Cancelled)
                } else {
                    result
                };
                *lock_unpoisoned(&outcome) = Some(result);
            });
        match spawn_result {
            Ok(_) => {
                unsafe {
                    *out_handle = handle;
                }
                STATUS_OK
            }
            Err(e) => {
                lock_unpoisoned(&ctx.host_calls).calls.remove(&handle);
                lock_unpoisoned(&ctx.logs).push(LogEntry {
                    plugin: ctx.identity.clone(),
                    level: 3,
                    message: format!("failed to spawn host call: {e}"),
                });
                STATUS_INVALID_ARGUMENT
            }
        }
    }))
    .unwrap_or(STATUS_PANIC)
}

fn bytes_into_ffi(mut data: Vec<u8>) -> microchat_api::FfiBuffer {
    if data.is_empty() || data.len() > MAX_RESPONSE_BYTES {
        return microchat_api::FfiBuffer::default();
    }
    data.shrink_to_fit();
    let mut data = std::mem::ManuallyDrop::new(data);
    microchat_api::FfiBuffer {
        ptr: data.as_mut_ptr(),
        len: data.len(),
        cap: data.capacity(),
    }
}

extern "C" fn host_call_poll(ctx_ptr: *mut c_void, handle: u64, out: *mut HostPollOut) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if out.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        unsafe {
            *out = HostPollOut::default();
        }
        let Some(ctx) = ctx_from(ctx_ptr) else {
            return STATUS_INVALID_ARGUMENT;
        };
        let (outcome, cancel) = {
            let table = lock_unpoisoned(&ctx.host_calls);
            match table.calls.get(&handle) {
                Some(slot) => (slot.outcome.clone(), slot.cancel.clone()),
                None => return STATUS_NOT_FOUND,
            }
        };
        let taken = {
            let mut guard = lock_unpoisoned(&outcome);
            guard.take()
        };
        let Some(result) = taken else {
            return if cancel.load(Ordering::SeqCst) {
                // Keep the handle until the worker finishes; cancellation is
                // cooperative and the worker will publish a cancelled result.
                STATUS_PENDING
            } else {
                STATUS_PENDING
            };
        };
        lock_unpoisoned(&ctx.host_calls).calls.remove(&handle);
        match result {
            Ok(data) => {
                let len = data.len();
                let buf = bytes_into_ffi(data);
                if len > 0 && buf.len == 0 {
                    return STATUS_INVALID_ARGUMENT;
                }
                unsafe {
                    (*out).status = STATUS_OK;
                    (*out).buffer = buf;
                }
                STATUS_OK
            }
            Err(err) => {
                let status = err.status_code();
                let message = err.to_string();
                let buf = bytes_into_ffi(message.into_bytes());
                unsafe {
                    (*out).status = status;
                    (*out).buffer = buf;
                }
                status
            }
        }
    }))
    .unwrap_or(STATUS_PANIC)
}

extern "C" fn host_call_cancel(ctx_ptr: *mut c_void, handle: u64) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(ctx) = ctx_from(ctx_ptr) else {
            return STATUS_INVALID_ARGUMENT;
        };
        let table = lock_unpoisoned(&ctx.host_calls);
        match table.calls.get(&handle) {
            Some(slot) => {
                slot.cancel.store(true, Ordering::SeqCst);
                STATUS_OK
            }
            None => STATUS_NOT_FOUND,
        }
    }))
    .unwrap_or(STATUS_PANIC)
}

extern "C" fn host_is_cancelled(ctx_ptr: *mut c_void, invocation_id: u64) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(ctx) = ctx_from(ctx_ptr) else {
            return 1;
        };
        let state = lock_unpoisoned(&ctx.instance_state);
        match state.calls.get(&invocation_id) {
            Some(flag) => {
                if flag.load(Ordering::SeqCst) {
                    1
                } else {
                    0
                }
            }
            None => 1,
        }
    }))
    .unwrap_or(1)
}

extern "C" fn host_free_buffer(ctx_ptr: *mut c_void, ptr: *mut u8, len: usize, cap: usize) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_ctx) = ctx_from(ctx_ptr) else {
            return;
        };
        if ptr.is_null() {
            return;
        }
        if cap == 0 || len > cap || cap > MAX_RESPONSE_BYTES {
            return;
        }
        unsafe {
            let _ = Vec::from_raw_parts(ptr, len, cap);
        }
    }));
}

extern "C" fn host_notify(
    ctx_ptr: *mut c_void,
    kind: u32,
    ptr: *const u8,
    len: usize,
) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(ctx) = ctx_from(ctx_ptr) else {
            return STATUS_INVALID_ARGUMENT;
        };
        if len > MAX_INPUT_BYTES || (len > 0 && ptr.is_null()) {
            return STATUS_INVALID_ARGUMENT;
        }
        let payload = if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        };
        lock_unpoisoned(&ctx.events).push(HostEvent {
            plugin: ctx.identity.clone(),
            version: ctx.version.clone(),
            kind,
            payload,
        });
        STATUS_OK
    }))
    .unwrap_or(STATUS_PANIC)
}

fn dispatch_provider_request(
    broker: &Arc<dyn ProviderBroker>,
    payload: &[u8],
    cancel: &AtomicBool,
) -> Result<Vec<u8>, RuntimeError> {
    let parts = decode_parts(payload)
        .map_err(|e| RuntimeError::InvalidArgument(format!("malformed provider payload: {e}")))?;
    match parts.first().map(|p| p.as_slice()) {
        Some(b"list") if parts.len() == 1 => {
            let entries = broker.list()?;
            encode_provider(&entries)
                .map_err(|e| RuntimeError::Io(format!("encode provider list: {e}")))
        }
        Some(b"call") if parts.len() == 4 => {
            let identity = std::str::from_utf8(&parts[1])
                .map_err(|_| RuntimeError::InvalidArgument("provider identity is not UTF-8".into()))?;
            let method = std::str::from_utf8(&parts[2])
                .ok()
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| {
                    RuntimeError::InvalidArgument("provider method must be a u32".into())
                })?;
            broker.call(identity, method, &parts[3], cancel)
        }
        _ => Err(RuntimeError::InvalidArgument(
            "provider call expects [list] or [call, identity, method, payload]".into(),
        )),
    }
}

fn build_host_context(
    info: &InstanceInfo,
    requested: u64,
    runtime: Arc<dyn HostRuntime>,
    provider_broker: Arc<dyn ProviderBroker>,
    data_dir: PathBuf,
    instance_state: Arc<Mutex<InstanceState>>,
    logs: Arc<Mutex<Vec<LogEntry>>>,
    events: Arc<Mutex<Vec<HostEvent>>>,
) -> Box<HostContext> {
    let mut boxed = Box::new(HostContext {
        magic: HOST_CONTEXT_MAGIC,
        api: HostApi {
            abi_version: ABI_VERSION,
            reserved: 0,
            ctx: std::ptr::null_mut(),
            log: Some(host_log),
            call_start: Some(host_call_start),
            call_poll: Some(host_call_poll),
            call_cancel: Some(host_call_cancel),
            is_cancelled: Some(host_is_cancelled),
            free_host_buffer: Some(host_free_buffer),
            notify: Some(host_notify),
        },
        identity: info.identity.clone(),
        requested,
        runtime,
        provider_broker,
        data_dir,
        instance_state,
        host_calls: Mutex::new(HostCallTable {
            next_handle: 0,
            calls: HashMap::new(),
        }),
        logs,
        events,
        version: info.version.clone(),
    });
    let ptr = (&mut *boxed) as *mut HostContext as *mut c_void;
    boxed.api.ctx = ptr;
    boxed
}

static IMAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn materialize_image(images_dir: &Path, hash: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    fs::create_dir_all(images_dir)
        .map_err(|e| format!("create images dir {}: {e}", images_dir.display()))?;
    let suffix = std::env::consts::DLL_SUFFIX;
    let final_path = images_dir.join(format!("{hash}{suffix}"));
    match fs::read(&final_path) {
        Ok(existing) if existing == bytes => return Ok(final_path),
        Ok(_) => {
            // On Windows a loaded DLL can be locked and rename cannot replace an
            // existing destination; only remove a stale image with different
            // contents there. Unix relies on atomic rename-over-existing below.
            #[cfg(windows)]
            fs::remove_file(&final_path).map_err(|e| {
                format!(
                    "remove stale snapshot copy {}: {e}",
                    final_path.display()
                )
            })?;
        }
        Err(_) => {}
    }
    let counter = IMAGE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmp_path = images_dir.join(format!(".{hash}.{}.{counter}.tmp", std::process::id()));
    fs::write(&tmp_path, bytes)
        .map_err(|e| format!("write snapshot copy {}: {e}", tmp_path.display()))?;
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "commit snapshot copy {}: {e}",
            final_path.display()
        ));
    }
    Ok(final_path)
}

pub struct PluginInstance {
    pub info: InstanceInfo,
    entry: EntryPoints,
    raw_instance: *mut c_void,
    library: Mutex<Option<NativeLibrary>>,
    call_lock: Mutex<()>,
    state: Arc<Mutex<InstanceState>>,
    cv: Condvar,
    next_invocation: AtomicU64,
    host_context: Box<HostContext>,
    shutdown_done: AtomicBool,
}

// Entry point calls are serialized by call_lock and draining waits until no
// in-flight call can touch plugin code before unloading the library.
unsafe impl Send for PluginInstance {}
unsafe impl Sync for PluginInstance {}

impl PluginInstance {
    pub fn load(
        info: InstanceInfo,
        snapshot_bytes: &[u8],
        images_dir: &Path,
        runtime: Arc<dyn HostRuntime>,
        provider_broker: Arc<dyn ProviderBroker>,
        data_dir: PathBuf,
        logs: Arc<Mutex<Vec<LogEntry>>>,
        events: Arc<Mutex<Vec<HostEvent>>>,
    ) -> Result<Arc<Self>, String> {
        let image_path = materialize_image(images_dir, &info.hash, snapshot_bytes)?;
        let library = NativeLibrary::open(&image_path)?;
        let entry = EntryPoints::resolve(&library)?;
        let state = Arc::new(Mutex::new(InstanceState {
            accepting: false,
            inflight: 1,
            calls: HashMap::new(),
        }));
        let host_context = build_host_context(
            &info,
            info.requested,
            runtime,
            provider_broker,
            data_dir,
            state.clone(),
            logs,
            events,
        );
        let mut raw_instance: *mut c_void = std::ptr::null_mut();
        let status = (entry.create)(
            &host_context.api as *const HostApi,
            std::ptr::null(),
            0,
            &mut raw_instance,
        );
        if status != STATUS_OK || raw_instance.is_null() {
            drop(library);
            drop(host_context);
            return Err(format!(
                "plugin create failed: {}",
                status_name(status)
            ));
        }
        {
            let mut st = lock_unpoisoned(&state);
            st.inflight = 0;
            st.accepting = true;
        }
        Ok(Arc::new(Self {
            info,
            entry,
            raw_instance,
            library: Mutex::new(Some(library)),
            call_lock: Mutex::new(()),
            state,
            cv: Condvar::new(),
            next_invocation: AtomicU64::new(0),
            host_context,
            shutdown_done: AtomicBool::new(false),
        }))
    }

    pub fn is_accepting(&self) -> bool {
        lock_unpoisoned(&self.state).accepting
    }

    fn finish_call(&self, invocation_id: u64) {
        let mut st = lock_unpoisoned(&self.state);
        st.calls.remove(&invocation_id);
        st.inflight -= 1;
        self.cv.notify_all();
    }

    fn invoke_locked(
        &self,
        invocation_id: u64,
        capability: u64,
        method: u32,
        payload: &[u8],
        session_id: u64,
        message_id: u64,
    ) -> Result<Vec<u8>, InvokeError> {
        let req = PluginInvokeRequest {
            header: InvocationHeader {
                invocation_id,
                session_id,
                message_id,
                capability,
                method,
                reserved: 0,
            },
            input_ptr: payload.as_ptr(),
            input_len: payload.len(),
            host: &self.host_context.api as *const HostApi,
        };
        let mut resp = PluginInvokeResponse::default();
        let status = (self.entry.invoke)(self.raw_instance, &req, &mut resp);
        let buffer = resp.buffer;
        let mut bytes = Vec::new();
        let mut buffer_valid = true;
        if buffer.len > 0 {
            if buffer.ptr.is_null()
                || buffer.len > MAX_RESPONSE_BYTES
                || buffer.len > buffer.cap
                || buffer.cap == 0
            {
                buffer_valid = false;
            } else {
                bytes.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(buffer.ptr, buffer.len)
                });
            }
        }
        if buffer_valid && !buffer.ptr.is_null() && buffer.cap > 0 && buffer.cap <= MAX_RESPONSE_BYTES
        {
            let _ = (self.entry.free_buffer)(buffer.ptr, buffer.len, buffer.cap);
        }
        if status == STATUS_OK {
            if !buffer_valid {
                return Err(InvokeError::new(
                    STATUS_INVALID_ARGUMENT,
                    "plugin returned invalid response buffer",
                ));
            }
            Ok(bytes)
        } else {
            let message = if bytes.is_empty() {
                status_name(status).to_string()
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            Err(InvokeError::new(status, message))
        }
    }

    pub fn invoke(
        &self,
        capability: u64,
        method: u32,
        payload: &[u8],
        session_id: u64,
        message_id: u64,
    ) -> Result<Vec<u8>, InvokeError> {
        if payload.len() > MAX_INPUT_BYTES {
            return Err(InvokeError::new(
                STATUS_INVALID_ARGUMENT,
                "invocation payload exceeds limit",
            ));
        }
        let invocation_id = {
            let mut st = lock_unpoisoned(&self.state);
            if !st.accepting {
                return Err(InvokeError::new(
                    STATUS_CANCELLED,
                    "plugin instance is not accepting work",
                ));
            }
            let id = self.next_invocation.fetch_add(1, Ordering::SeqCst) + 1;
            st.calls.insert(id, Arc::new(AtomicBool::new(false)));
            st.inflight += 1;
            id
        };
        let result = {
            let _guard = lock_unpoisoned(&self.call_lock);
            self.invoke_locked(
                invocation_id,
                capability,
                method,
                payload,
                session_id,
                message_id,
            )
        };
        self.finish_call(invocation_id);
        result
    }

    /// Stops accepting work and cancels all active calls cooperatively, then
    /// waits until no host entry point is active in this library.
    pub fn cancel_and_drain(&self) {
        let mut st = lock_unpoisoned(&self.state);
        st.accepting = false;
        for flag in st.calls.values() {
            flag.store(true, Ordering::SeqCst);
        }
        while st.inflight > 0 {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Stops accepting work and lets all in-flight calls finish normally.
    pub fn drain_graceful(&self) {
        let mut st = lock_unpoisoned(&self.state);
        st.accepting = false;
        while st.inflight > 0 {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Destroys the plugin instance through its tracked entry point and
    /// unloads the native library with dlclose (Unix) or FreeLibrary (Windows).
    /// Safe only after draining.
    pub fn shutdown(&self) {
        if self.shutdown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut st = lock_unpoisoned(&self.state);
            st.accepting = false;
            // Defensive: never unload while plugin code could still be active.
            while st.inflight > 0 {
                st = self
                    .cv
                    .wait(st)
                    .unwrap_or_else(|p| p.into_inner());
            }
            st.inflight += 1;
        }
        let _guard = lock_unpoisoned(&self.call_lock);
        let status = (self.entry.destroy)(
            self.raw_instance,
            &self.host_context.api as *const HostApi,
        );
        if status != STATUS_OK {
            lock_unpoisoned(&self.host_context.logs).push(LogEntry {
                plugin: self.info.identity.clone(),
                level: 3,
                message: format!("plugin destroy returned {}", status_name(status)),
            });
        }
        let library = lock_unpoisoned(&self.library).take();
        drop(library);
        let mut st = lock_unpoisoned(&self.state);
        st.inflight -= 1;
        self.cv.notify_all();
    }
}

impl Drop for PluginInstance {
    fn drop(&mut self) {
        if !self.shutdown_done.load(Ordering::SeqCst) {
            self.shutdown();
        }
    }
}
