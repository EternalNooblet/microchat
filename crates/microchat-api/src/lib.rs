//! Versioned plugin ABI, FFI-safe data types, and shared kernel types for Microchat.
//!
//! Only handles and plain buffers cross the native library boundary. Rust trait
//! objects and owned Rust values never cross it.

use std::fmt;

mod provider;
mod ui;
pub use provider::*;
pub use ui::*;

pub const ABI_VERSION: u32 = 2;
pub const METADATA_FORMAT_VERSION: u32 = 1;
pub const METADATA_MAGIC: [u8; 8] = *b"MCHATPL1";

pub const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Capability and permission declarations
// ---------------------------------------------------------------------------

/// Capabilities a plugin can provide/register with the host.
pub const CAP_CHAT_MESSAGE: u64 = 1 << 0;
/// A host-driven full-screen UI shell. The host sends UI state snapshots and
/// executes actions returned by the plugin.
pub const CAP_UI_SHELL: u64 = 1 << 1;
/// An LLM provider plugin invoked by the `microproviders` host through the
/// host-mediated provider broker.
pub const CAP_LLM_PROVIDER: u64 = 1 << 2;
pub const PROVIDED_CAPABILITIES_ALL: u64 = CAP_CHAT_MESSAGE | CAP_UI_SHELL | CAP_LLM_PROVIDER;

/// Host runtime permissions a plugin can request. The host enforces these at
/// every host call; a plugin never receives access it did not declare.
pub const PERM_MODEL: u64 = 1 << 0;
pub const PERM_HTTP: u64 = 1 << 1;
pub const PERM_FILESYSTEM: u64 = 1 << 2;
pub const PERM_TERMINAL: u64 = 1 << 3;
pub const PERM_SECRETS: u64 = 1 << 4;
pub const PERM_STORAGE: u64 = 1 << 5;
/// List and call active `llm.provider` plugins through the host broker.
pub const PERM_PROVIDERS: u64 = 1 << 6;
pub const REQUESTED_PERMISSIONS_ALL: u64 = PERM_MODEL
    | PERM_HTTP
    | PERM_FILESYSTEM
    | PERM_TERMINAL
    | PERM_SECRETS
    | PERM_STORAGE
    | PERM_PROVIDERS;

/// Host capability codes used with the async host call handle API.
pub const HOST_CAP_MODEL: u32 = 1;
pub const HOST_CAP_HTTP: u32 = 2;
pub const HOST_CAP_FILESYSTEM: u32 = 3;
pub const HOST_CAP_TERMINAL: u32 = 4;
pub const HOST_CAP_SECRETS: u32 = 5;
pub const HOST_CAP_STORAGE: u32 = 6;
pub const HOST_CAP_PROVIDER: u32 = 7;

/// Host notification kinds sent by plugins through the notify callback.
pub const HOST_EVENT_CHAT_JOB: u32 = 1;

/// Capability methods.
pub const METHOD_CHAT_SEND: u32 = 1;
/// Host-initiated provider control commands (`/providers`, `/provider`,
/// `/model`, session inheritance) routed to chat plugins; unsupported plugins
/// ignore them.
pub const METHOD_CHAT_CONTROL: u32 = 2;
/// Start an asynchronous chat request; returns an opaque job id.
pub const METHOD_CHAT_START: u32 = 3;
pub const METHOD_UI_TICK: u32 = 1;
/// Provider plugin methods.
pub const METHOD_PROVIDER_INFO: u32 = 1;
pub const METHOD_PROVIDER_BUILD_REQUEST: u32 = 2;
pub const METHOD_PROVIDER_PARSE_RESPONSE: u32 = 3;

/// Human-readable names shown in consent menus.
pub fn capability_name(bit: u64) -> &'static str {
    match bit {
        CAP_CHAT_MESSAGE => "chat.message",
        CAP_UI_SHELL => "ui.shell",
        CAP_LLM_PROVIDER => "llm.provider",
        _ => "unknown",
    }
}

pub fn permission_name(bit: u64) -> &'static str {
    match bit {
        PERM_MODEL => "model.call",
        PERM_HTTP => "http.request",
        PERM_FILESYSTEM => "filesystem.access",
        PERM_TERMINAL => "terminal.exec",
        PERM_SECRETS => "secrets.read",
        PERM_STORAGE => "storage.kv",
        PERM_PROVIDERS => "providers.call",
        _ => "unknown",
    }
}

pub fn host_capability_name(code: u32) -> &'static str {
    match code {
        HOST_CAP_MODEL => "model.call",
        HOST_CAP_HTTP => "http.request",
        HOST_CAP_FILESYSTEM => "filesystem.access",
        HOST_CAP_TERMINAL => "terminal.exec",
        HOST_CAP_SECRETS => "secrets.read",
        HOST_CAP_STORAGE => "storage.kv",
        HOST_CAP_PROVIDER => "providers.call",
        _ => "unknown",
    }
}

pub fn required_permission_for_host_cap(code: u32) -> Option<u64> {
    match code {
        HOST_CAP_MODEL => Some(PERM_MODEL),
        HOST_CAP_HTTP => Some(PERM_HTTP),
        HOST_CAP_FILESYSTEM => Some(PERM_FILESYSTEM),
        HOST_CAP_TERMINAL => Some(PERM_TERMINAL),
        HOST_CAP_SECRETS => Some(PERM_SECRETS),
        HOST_CAP_STORAGE => Some(PERM_STORAGE),
        HOST_CAP_PROVIDER => Some(PERM_PROVIDERS),
        _ => None,
    }
}

/// Formats a capability/permission bitset for the menu.
pub fn format_bits(bits: u64, permission: bool) -> String {
    if bits == 0 {
        return "(none)".to_string();
    }
    let mut parts = Vec::new();
    for i in 0..64u32 {
        let bit = 1u64 << i;
        if bits & bit != 0 {
            let name = if permission {
                permission_name(bit)
            } else {
                capability_name(bit)
            };
            if name == "unknown" {
                parts.push(format!("unknown(0x{bit:x})"));
            } else {
                parts.push(name.to_string());
            }
        }
    }
    parts.join(", ")
}

// ---------------------------------------------------------------------------
// Status codes
// ---------------------------------------------------------------------------

pub const STATUS_OK: i32 = 0;
pub const STATUS_ERROR: i32 = 1;
pub const STATUS_PANIC: i32 = 2;
pub const STATUS_INVALID_ARGUMENT: i32 = 3;
pub const STATUS_PERMISSION_DENIED: i32 = 4;
pub const STATUS_NOT_FOUND: i32 = 5;
pub const STATUS_CANCELLED: i32 = 6;
pub const STATUS_UNSUPPORTED: i32 = 7;
pub const STATUS_IO: i32 = 8;
pub const STATUS_PENDING: i32 = 101;

pub fn status_name(code: i32) -> &'static str {
    match code {
        STATUS_OK => "ok",
        STATUS_ERROR => "error",
        STATUS_PANIC => "panic",
        STATUS_INVALID_ARGUMENT => "invalid argument",
        STATUS_PERMISSION_DENIED => "permission denied",
        STATUS_NOT_FOUND => "not found",
        STATUS_CANCELLED => "cancelled",
        STATUS_UNSUPPORTED => "unsupported",
        STATUS_IO => "io error",
        STATUS_PENDING => "pending",
        _ => "unknown status",
    }
}

// ---------------------------------------------------------------------------
// Embedded metadata
// ---------------------------------------------------------------------------

/// Fixed-size metadata record embedded in a dedicated read-only section of a
/// plugin native library. The host scans the snapshot bytes for the magic
/// without loading or executing the library.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PluginMetadataRecord {
    pub magic: [u8; 8],
    pub abi_version: u32,
    pub format_version: u32,
    pub provided_capabilities: u64,
    pub requested_permissions: u64,
    pub name: [u8; 64],
    pub version: [u8; 32],
    pub description: [u8; 160],
}

const fn copy_cstr(dest: &mut [u8], src: &[u8]) {
    if src.len() >= dest.len() {
        panic!("metadata field too long");
    }
    let mut i = 0;
    while i < src.len() {
        dest[i] = src[i];
        i += 1;
    }
}

impl PluginMetadataRecord {
    pub const fn new(
        name: &str,
        version: &str,
        description: &str,
        abi_version: u32,
        provided_capabilities: u64,
        requested_permissions: u64,
    ) -> Self {
        let mut rec = Self {
            magic: METADATA_MAGIC,
            abi_version,
            format_version: METADATA_FORMAT_VERSION,
            provided_capabilities,
            requested_permissions,
            name: [0; 64],
            version: [0; 32],
            description: [0; 160],
        };
        copy_cstr(&mut rec.name, name.as_bytes());
        copy_cstr(&mut rec.version, version.as_bytes());
        copy_cstr(&mut rec.description, description.as_bytes());
        rec
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginMetadata {
    pub name: String,
    pub version: String,
    pub description: String,
    pub abi_version: u32,
    pub provided_capabilities: u64,
    pub requested_permissions: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetadataError {
    NotFound,
    UnsupportedFormat(u32),
    UnsupportedAbi { found: u32, expected: u32 },
    InvalidField(&'static str),
    UnknownCapability(u64),
    UnknownPermission(u64),
}

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MetadataError::NotFound => write!(f, "no embedded plugin metadata found"),
            MetadataError::UnsupportedFormat(v) => {
                write!(f, "unsupported metadata format version {v}")
            }
            MetadataError::UnsupportedAbi { found, expected } => write!(
                f,
                "plugin ABI version {found} is incompatible with host ABI version {expected}"
            ),
            MetadataError::InvalidField(field) => write!(f, "invalid metadata field: {field}"),
            MetadataError::UnknownCapability(bits) => {
                write!(f, "unknown declared capability bits 0x{bits:x}")
            }
            MetadataError::UnknownPermission(bits) => {
                write!(f, "unknown requested permission bits 0x{bits:x}")
            }
        }
    }
}

impl std::error::Error for MetadataError {}

fn read_u32(bytes: &[u8], off: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&bytes[off..off + 4]);
    u32::from_ne_bytes(b)
}

fn read_u64(bytes: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[off..off + 8]);
    u64::from_ne_bytes(b)
}

fn cstr_from(bytes: &[u8], name: &'static str) -> Result<String, MetadataError> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let value = std::str::from_utf8(&bytes[..end]).map_err(|_| MetadataError::InvalidField(name))?;
    Ok(value.to_string())
}

/// Scans raw snapshot bytes for embedded metadata and validates it.
pub fn parse_metadata(bytes: &[u8]) -> Result<PluginMetadata, MetadataError> {
    const SIZE: usize = std::mem::size_of::<PluginMetadataRecord>();
    if bytes.len() < SIZE {
        return Err(MetadataError::NotFound);
    }
    let mut pos = 0usize;
    let mut record_off = None;
    while pos + METADATA_MAGIC.len() <= bytes.len() {
        if bytes[pos..pos + METADATA_MAGIC.len()] == METADATA_MAGIC {
            if pos + SIZE <= bytes.len() {
                record_off = Some(pos);
                break;
            }
        }
        pos += 1;
    }
    let off = record_off.ok_or(MetadataError::NotFound)?;
    let rec = &bytes[off..off + SIZE];
    let abi_version = read_u32(rec, 8);
    let format_version = read_u32(rec, 12);
    let provided = read_u64(rec, 16);
    let requested = read_u64(rec, 24);
    if format_version != METADATA_FORMAT_VERSION {
        return Err(MetadataError::UnsupportedFormat(format_version));
    }
    if abi_version != ABI_VERSION {
        return Err(MetadataError::UnsupportedAbi {
            found: abi_version,
            expected: ABI_VERSION,
        });
    }
    if provided & !PROVIDED_CAPABILITIES_ALL != 0 {
        return Err(MetadataError::UnknownCapability(
            provided & !PROVIDED_CAPABILITIES_ALL,
        ));
    }
    if requested & !REQUESTED_PERMISSIONS_ALL != 0 {
        return Err(MetadataError::UnknownPermission(
            requested & !REQUESTED_PERMISSIONS_ALL,
        ));
    }
    if provided == 0 {
        return Err(MetadataError::InvalidField("provided_capabilities"));
    }
    let name = cstr_from(&rec[32..96], "name")?;
    let version = cstr_from(&rec[96..128], "version")?;
    let description = cstr_from(&rec[128..288], "description")?;
    if name.is_empty() || name.len() > 63 {
        return Err(MetadataError::InvalidField("name"));
    }
    if version.is_empty() || version.len() > 31 {
        return Err(MetadataError::InvalidField("version"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
    {
        return Err(MetadataError::InvalidField("name"));
    }
    if !version
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return Err(MetadataError::InvalidField("version"));
    }
    if description.len() > 159 || description.chars().any(|c| c.is_control()) {
        return Err(MetadataError::InvalidField("description"));
    }
    Ok(PluginMetadata {
        name,
        version,
        description,
        abi_version,
        provided_capabilities: provided,
        requested_permissions: requested,
    })
}

// ---------------------------------------------------------------------------
// C ABI types
// ---------------------------------------------------------------------------

/// Owned byte buffer. Allocation and freeing always happen on the owner side:
/// plugin responses are freed by `microchat_plugin_free_buffer`; host buffers
/// are freed through `HostApi::free_host_buffer`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FfiBuffer {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

impl Default for FfiBuffer {
    fn default() -> Self {
        Self {
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HostPollOut {
    pub status: i32,
    pub buffer: FfiBuffer,
}

impl Default for HostPollOut {
    fn default() -> Self {
        Self {
            status: STATUS_PENDING,
            buffer: FfiBuffer::default(),
        }
    }
}

/// Host callback table. `ctx` is an opaque host-owned handle; all callbacks
/// validate it, payload lengths, and handles before doing work.
#[repr(C)]
pub struct HostApi {
    pub abi_version: u32,
    pub reserved: u32,
    pub ctx: *mut std::ffi::c_void,
    pub log: Option<extern "C" fn(ctx: *mut std::ffi::c_void, level: u32, ptr: *const u8, len: usize)>,
    pub call_start: Option<
        extern "C" fn(
            ctx: *mut std::ffi::c_void,
            capability: u32,
            ptr: *const u8,
            len: usize,
            out_handle: *mut u64,
        ) -> i32,
    >,
    pub call_poll: Option<
        extern "C" fn(
            ctx: *mut std::ffi::c_void,
            handle: u64,
            out: *mut HostPollOut,
        ) -> i32,
    >,
    pub call_cancel: Option<
        extern "C" fn(ctx: *mut std::ffi::c_void, handle: u64) -> i32,
    >,
    pub is_cancelled:
        Option<extern "C" fn(ctx: *mut std::ffi::c_void, invocation_id: u64) -> i32>,
    pub free_host_buffer:
        Option<extern "C" fn(ctx: *mut std::ffi::c_void, ptr: *mut u8, len: usize, cap: usize)>,
    /// Posts a host event (kind + payload). The callback is non-blocking and
    /// only queues data for the host loop; plugins must not use it for polling.
    pub notify: Option<
        extern "C" fn(
            ctx: *mut std::ffi::c_void,
            kind: u32,
            ptr: *const u8,
            len: usize,
        ) -> i32,
    >,
}

unsafe impl Send for HostApi {}
unsafe impl Sync for HostApi {}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InvocationHeader {
    pub invocation_id: u64,
    pub session_id: u64,
    pub message_id: u64,
    pub capability: u64,
    pub method: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PluginInvokeRequest {
    pub header: InvocationHeader,
    pub input_ptr: *const u8,
    pub input_len: usize,
    pub host: *const HostApi,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PluginInvokeResponse {
    pub buffer: FfiBuffer,
}

// Symbol names required from every plugin library.
pub const SYM_CREATE: &[u8] = b"microchat_plugin_create";
pub const SYM_INVOKE: &[u8] = b"microchat_plugin_invoke";
pub const SYM_DESTROY: &[u8] = b"microchat_plugin_destroy";
pub const SYM_FREE_BUFFER: &[u8] = b"microchat_plugin_free_buffer";

pub type PluginCreateFn = extern "C" fn(
    host: *const HostApi,
    config_ptr: *const u8,
    config_len: usize,
    out_instance: *mut *mut std::ffi::c_void,
) -> i32;
pub type PluginInvokeFn = extern "C" fn(
    instance: *mut std::ffi::c_void,
    req: *const PluginInvokeRequest,
    out_response: *mut PluginInvokeResponse,
) -> i32;
pub type PluginDestroyFn =
    extern "C" fn(instance: *mut std::ffi::c_void, host: *const HostApi) -> i32;
pub type PluginFreeBufferFn = extern "C" fn(ptr: *mut u8, len: usize, cap: usize) -> i32;

// ---------------------------------------------------------------------------
// Part encoding used for host runtime capability payloads
// ---------------------------------------------------------------------------

/// Encodes a list of byte-string parts as `[u32 little-endian length][bytes]...`.
pub fn encode_parts(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(total);
    for part in parts {
        out.extend_from_slice(&(part.len() as u32).to_le_bytes());
        out.extend_from_slice(part);
    }
    out
}

pub fn decode_parts(mut bytes: &[u8]) -> Result<Vec<Vec<u8>>, DecodeError> {
    let mut parts = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() < 4 || parts.len() >= 64 {
            return Err(DecodeError);
        }
        let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        bytes = &bytes[4..];
        if len > MAX_INPUT_BYTES || bytes.len() < len {
            return Err(DecodeError);
        }
        parts.push(bytes[..len].to_vec());
        bytes = &bytes[len..];
    }
    Ok(parts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeError;

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed part-encoded payload")
    }
}

impl std::error::Error for DecodeError {}

// ---------------------------------------------------------------------------
// Shared kernel message, session, storage, and error types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub id: u64,
    pub session_id: u64,
    pub role: Role,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: u64,
    pub title: String,
    pub messages: Vec<Message>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageEntry {
    pub key: String,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelError {
    InvalidArgument(String),
    PermissionDenied(String),
    NotFound(String),
    Cancelled,
    Unsupported(String),
    Io(String),
    Plugin(String),
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KernelError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            KernelError::PermissionDenied(m) => write!(f, "permission denied: {m}"),
            KernelError::NotFound(m) => write!(f, "not found: {m}"),
            KernelError::Cancelled => write!(f, "cancelled"),
            KernelError::Unsupported(m) => write!(f, "unsupported: {m}"),
            KernelError::Io(m) => write!(f, "io error: {m}"),
            KernelError::Plugin(m) => write!(f, "plugin error: {m}"),
        }
    }
}

impl std::error::Error for KernelError {}
