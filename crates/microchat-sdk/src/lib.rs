//! Safe Rust authoring SDK for Microchat native plugins.
//!
//! Implement [`Plugin`] and invoke [`export_plugin!`] once to export the small
//! versioned C ABI. All exported entry points contain panics at the boundary.

use std::fmt;
use std::time::Duration;

pub use microchat_api::*;

/// Result of one asynchronous host capability call poll.
#[derive(Clone, Debug)]
pub enum HostPoll {
    Pending,
    Ready(Vec<u8>),
    Error { status: i32, message: String },
}

#[derive(Clone, Debug)]
pub enum HostCallError {
    Host { status: i32, message: String },
    Cancelled,
    InvalidHost,
}

impl fmt::Display for HostCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostCallError::Host { status, message } => {
                if message.is_empty() {
                    write!(f, "host call failed ({})", status_name(*status))
                } else {
                    write!(f, "host call failed: {message}")
                }
            }
            HostCallError::Cancelled => write!(f, "host call cancelled"),
            HostCallError::InvalidHost => write!(f, "invalid host API table"),
        }
    }
}

impl std::error::Error for HostCallError {}

/// Error returned by a plugin invocation handler.
#[derive(Clone, Debug)]
pub struct PluginError {
    pub code: i32,
    pub message: String,
}

impl PluginError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        let code = if code == STATUS_OK { STATUS_ERROR } else { code };
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::new(STATUS_ERROR, message)
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(STATUS_INVALID_ARGUMENT, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(STATUS_CANCELLED, message)
    }
}

impl From<HostCallError> for PluginError {
    fn from(value: HostCallError) -> Self {
        match value {
            HostCallError::Host { status, message } => {
                let status = if status == STATUS_OK {
                    STATUS_ERROR
                } else {
                    status
                };
                Self::new(status, message)
            }
            HostCallError::Cancelled => Self::cancelled("host call cancelled"),
            HostCallError::InvalidHost => Self::invalid_argument("invalid host API table"),
        }
    }
}

/// Safe wrapper around the host callback table passed into every entry point.
#[derive(Clone, Copy)]
pub struct Host {
    api: *const HostApi,
}

// The host API table and its context are immutable/thread-safe for the lifetime
// of an instance; all calls go through validated host callbacks.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    pub(crate) unsafe fn from_raw(api: *const HostApi) -> Result<Self, HostCallError> {
        if api.is_null() {
            return Err(HostCallError::InvalidHost);
        }
        let host = &*api;
        if host.abi_version != ABI_VERSION {
            return Err(HostCallError::InvalidHost);
        }
        if host.call_start.is_none()
            || host.call_poll.is_none()
            || host.call_cancel.is_none()
            || host.is_cancelled.is_none()
            || host.free_host_buffer.is_none()
            || host.notify.is_none()
        {
            return Err(HostCallError::InvalidHost);
        }
        Ok(Self { api })
    }

    fn table(&self) -> &HostApi {
        unsafe { &*self.api }
    }

    pub fn log(&self, level: u32, msg: impl AsRef<[u8]>) {
        if let Some(log) = self.table().log {
            let msg = msg.as_ref();
            log(self.table().ctx, level, msg.as_ptr(), msg.len());
        }
    }

    pub fn notify(&self, kind: u32, payload: &[u8]) -> Result<(), HostCallError> {
        let table = self.table();
        let notify = table.notify.ok_or(HostCallError::InvalidHost)?;
        let status = notify(table.ctx, kind, payload.as_ptr(), payload.len());
        if status == STATUS_OK {
            Ok(())
        } else {
            Err(HostCallError::Host {
                status,
                message: String::new(),
            })
        }
    }

    pub fn call_start(&self, capability: u32, payload: &[u8]) -> Result<u64, HostCallError> {
        let table = self.table();
        let start = table.call_start.ok_or(HostCallError::InvalidHost)?;
        let mut handle = 0u64;
        let status = start(
            table.ctx,
            capability,
            payload.as_ptr(),
            payload.len(),
            &mut handle,
        );
        if status != STATUS_OK {
            return Err(HostCallError::Host {
                status,
                message: String::new(),
            });
        }
        Ok(handle)
    }

    pub fn call_poll(&self, handle: u64) -> HostPoll {
        let table = self.table();
        let Some(poll) = table.call_poll else {
            return HostPoll::Error {
                status: STATUS_INVALID_ARGUMENT,
                message: "host call_poll callback missing".into(),
            };
        };
        let mut out = HostPollOut::default();
        let status = poll(table.ctx, handle, &mut out);
        if status == STATUS_PENDING {
            return HostPoll::Pending;
        }
        let buf = out.buffer;
        let mut bytes = Vec::new();
        if buf.len > 0 && !buf.ptr.is_null() && buf.len <= MAX_RESPONSE_BYTES && buf.len <= buf.cap {
            bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(buf.ptr, buf.len) });
        }
        if !buf.ptr.is_null() {
            if let Some(free) = table.free_host_buffer {
                if buf.cap > 0 && buf.cap <= MAX_RESPONSE_BYTES {
                    free(table.ctx, buf.ptr, buf.len, buf.cap);
                }
            }
        }
        if status == STATUS_OK {
            HostPoll::Ready(bytes)
        } else {
            HostPoll::Error {
                status,
                message: String::from_utf8_lossy(&bytes).into_owned(),
            }
        }
    }

    pub fn call_cancel(&self, handle: u64) -> Result<(), HostCallError> {
        let table = self.table();
        let cancel = table.call_cancel.ok_or(HostCallError::InvalidHost)?;
        let status = cancel(table.ctx, handle);
        if status == STATUS_OK {
            Ok(())
        } else {
            Err(HostCallError::Host {
                status,
                message: String::new(),
            })
        }
    }

    pub fn is_cancelled(&self, invocation_id: u64) -> bool {
        let table = self.table();
        if let Some(is_cancelled) = table.is_cancelled {
            is_cancelled(table.ctx, invocation_id) != 0
        } else {
            true
        }
    }

    /// Convenience helper that polls an async host call until completion while
    /// honoring cooperative cancellation of the current invocation.
    pub fn call_blocking(
        &self,
        invocation_id: u64,
        capability: u32,
        payload: &[u8],
    ) -> Result<Vec<u8>, HostCallError> {
        let handle = self.call_start(capability, payload)?;
        loop {
            if self.is_cancelled(invocation_id) {
                let _ = self.call_cancel(handle);
                return Err(HostCallError::Cancelled);
            }
            match self.call_poll(handle) {
                HostPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
                HostPoll::Ready(bytes) => return Ok(bytes),
                HostPoll::Error { status, message } => {
                    if status == STATUS_CANCELLED {
                        return Err(HostCallError::Cancelled);
                    }
                    return Err(HostCallError::Host { status, message });
                }
            }
        }
    }
}

/// Context for one plugin capability invocation.
pub struct CallContext<'a> {
    pub host: &'a Host,
    pub invocation_id: u64,
    pub session_id: u64,
    pub message_id: u64,
    pub capability: u64,
    pub method: u32,
    pub input: &'a [u8],
}

/// Implemented by every native plugin.
pub trait Plugin: Send + 'static {
    fn init(host: &Host, config: &[u8]) -> Result<Self, String>
    where
        Self: Sized;

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError>;

    fn shutdown(&mut self, _host: &Host) {}
}

#[doc(hidden)]
pub mod __private {
    pub use crate::{
        CallContext, FfiBuffer, Host, HostApi, Plugin, PluginError, PluginInvokeRequest,
        PluginInvokeResponse, PluginMetadataRecord, STATUS_ERROR, STATUS_INVALID_ARGUMENT,
        STATUS_OK, STATUS_PANIC,
    };
    use crate::{MAX_INPUT_BYTES, MAX_RESPONSE_BYTES, STATUS_CANCELLED};
    use std::ffi::c_void;

    pub fn buffer_from_vec(data: Vec<u8>) -> FfiBuffer {
        if data.is_empty() {
            return FfiBuffer::default();
        }
        if data.len() > MAX_RESPONSE_BYTES {
            return FfiBuffer::default();
        }
        let mut data = std::mem::ManuallyDrop::new(data);
        FfiBuffer {
            ptr: data.as_mut_ptr(),
            len: data.len(),
            cap: data.capacity(),
        }
    }

    pub unsafe fn validate_input<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], i32> {
        if len > MAX_INPUT_BYTES {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        if len == 0 {
            return Ok(&[]);
        }
        if ptr.is_null() {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        Ok(std::slice::from_raw_parts(ptr, len))
    }

    pub unsafe fn create_impl<P: Plugin>(
        host: *const HostApi,
        config_ptr: *const u8,
        config_len: usize,
        out_instance: *mut *mut c_void,
    ) -> i32 {
        if out_instance.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        *out_instance = std::ptr::null_mut();
        let host = match Host::from_raw(host) {
            Ok(h) => h,
            Err(_) => return STATUS_INVALID_ARGUMENT,
        };
        let config = match validate_input(config_ptr, config_len) {
            Ok(c) => c,
            Err(code) => return code,
        };
        match P::init(&host, config) {
            Ok(plugin) => {
                let boxed = Box::new(plugin);
                *out_instance = Box::into_raw(boxed) as *mut c_void;
                STATUS_OK
            }
            Err(message) => {
                host.log(3, format!("plugin init failed: {message}"));
                STATUS_ERROR
            }
        }
    }

    pub unsafe fn invoke_impl<P: Plugin>(
        instance: *mut c_void,
        req: *const PluginInvokeRequest,
        out: *mut PluginInvokeResponse,
    ) -> i32 {
        if out.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        *out = PluginInvokeResponse::default();
        if instance.is_null() || req.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        let req = &*req;
        let host = match Host::from_raw(req.host) {
            Ok(h) => h,
            Err(_) => return STATUS_INVALID_ARGUMENT,
        };
        let input = match validate_input(req.input_ptr, req.input_len) {
            Ok(i) => i,
            Err(code) => return code,
        };
        let plugin = &mut *(instance as *mut P);
        let ctx = CallContext {
            host: &host,
            invocation_id: req.header.invocation_id,
            session_id: req.header.session_id,
            message_id: req.header.message_id,
            capability: req.header.capability,
            method: req.header.method,
            input,
        };
        match plugin.invoke(&ctx) {
            Ok(data) => {
                if data.len() > MAX_RESPONSE_BYTES {
                    return STATUS_INVALID_ARGUMENT;
                }
                *out = PluginInvokeResponse {
                    buffer: buffer_from_vec(data),
                };
                STATUS_OK
            }
            Err(err) => {
                let code = if err.code == STATUS_OK || err.code == STATUS_CANCELLED {
                    if err.code == STATUS_CANCELLED {
                        STATUS_CANCELLED
                    } else {
                        STATUS_ERROR
                    }
                } else {
                    err.code
                };
                *out = PluginInvokeResponse {
                    buffer: buffer_from_vec(err.message.into_bytes()),
                };
                code
            }
        }
    }

    pub unsafe fn destroy_impl<P: Plugin>(
        instance: *mut c_void,
        host: *const HostApi,
    ) -> i32 {
        if instance.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        let host = match Host::from_raw(host) {
            Ok(h) => h,
            Err(_) => return STATUS_INVALID_ARGUMENT,
        };
        let mut plugin = Box::from_raw(instance as *mut P);
        plugin.shutdown(&host);
        STATUS_OK
    }

    pub unsafe fn free_buffer_impl(ptr: *mut u8, len: usize, cap: usize) -> i32 {
        if ptr.is_null() {
            return if len == 0 && cap == 0 {
                STATUS_OK
            } else {
                STATUS_INVALID_ARGUMENT
            };
        }
        if cap == 0 || len > cap || cap > MAX_RESPONSE_BYTES {
            return STATUS_INVALID_ARGUMENT;
        }
        let _ = Vec::from_raw_parts(ptr, len, cap);
        STATUS_OK
    }
}

/// Exports the versioned C ABI for a plugin type. This also embeds the
/// fixed-size metadata record in the `.microchat.meta` read-only section.
#[macro_export]
macro_rules! export_plugin {
    (
        plugin: $plugin:ty,
        name: $name:expr,
        version: $version:expr,
        description: $description:expr,
        provided: $provided:expr,
        requested: $requested:expr
    ) => {
        $crate::export_plugin!(
            plugin: $plugin,
            name: $name,
            version: $version,
            description: $description,
            provided: $provided,
            requested: $requested,
            abi_version: $crate::ABI_VERSION
        );
    };
    (
        plugin: $plugin:ty,
        name: $name:expr,
        version: $version:expr,
        description: $description:expr,
        provided: $provided:expr,
        requested: $requested:expr,
        abi_version: $abi:expr
    ) => {
        #[used]
        #[cfg_attr(target_os = "macos", link_section = "__DATA,__microchat_meta")]
        #[cfg_attr(target_os = "windows", link_section = ".mchat")]
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "windows")),
            link_section = ".microchat.meta"
        )]
        static __MICROCHAT_PLUGIN_METADATA: $crate::__private::PluginMetadataRecord =
            $crate::__private::PluginMetadataRecord::new(
                $name,
                $version,
                $description,
                $abi,
                $provided,
                $requested,
            );

        #[no_mangle]
        pub extern "C" fn microchat_plugin_create(
            host: *const $crate::__private::HostApi,
            config_ptr: *const u8,
            config_len: usize,
            out_instance: *mut *mut ::std::ffi::c_void,
        ) -> i32 {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| unsafe {
                $crate::__private::create_impl::<$plugin>(
                    host,
                    config_ptr,
                    config_len,
                    out_instance,
                )
            }))
            .unwrap_or($crate::__private::STATUS_PANIC)
        }

        #[no_mangle]
        pub extern "C" fn microchat_plugin_invoke(
            instance: *mut ::std::ffi::c_void,
            req: *const $crate::__private::PluginInvokeRequest,
            out: *mut $crate::__private::PluginInvokeResponse,
        ) -> i32 {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| unsafe {
                $crate::__private::invoke_impl::<$plugin>(instance, req, out)
            }))
            .unwrap_or($crate::__private::STATUS_PANIC)
        }

        #[no_mangle]
        pub extern "C" fn microchat_plugin_destroy(
            instance: *mut ::std::ffi::c_void,
            host: *const $crate::__private::HostApi,
        ) -> i32 {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| unsafe {
                $crate::__private::destroy_impl::<$plugin>(instance, host)
            }))
            .unwrap_or($crate::__private::STATUS_PANIC)
        }

        #[no_mangle]
        pub extern "C" fn microchat_plugin_free_buffer(
            ptr: *mut u8,
            len: usize,
            cap: usize,
        ) -> i32 {
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| unsafe {
                $crate::__private::free_buffer_impl(ptr, len, cap)
            }))
            .unwrap_or($crate::__private::STATUS_PANIC)
        }
    };
}
