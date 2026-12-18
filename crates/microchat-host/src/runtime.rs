//! Host-owned runtime capabilities: model, HTTP, filesystem, terminal,
//! secrets, and storage. Plugins reach these only through capability-gated,
//! handle-based host calls.

use microchat_api::{
    decode_parts, encode_parts, HOST_CAP_FILESYSTEM, HOST_CAP_HTTP, HOST_CAP_MODEL,
    HOST_CAP_SECRETS, HOST_CAP_STORAGE, HOST_CAP_TERMINAL, STATUS_CANCELLED,
    STATUS_INVALID_ARGUMENT, STATUS_IO, STATUS_NOT_FOUND, STATUS_UNSUPPORTED,
};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::sha256::sha256_hex;
use crate::state::hex_encode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    InvalidArgument(String),
    PermissionDenied(String),
    NotFound(String),
    Cancelled,
    Unsupported(String),
    Io(String),
}

impl RuntimeError {
    pub fn status_code(&self) -> i32 {
        match self {
            RuntimeError::InvalidArgument(_) => STATUS_INVALID_ARGUMENT,
            RuntimeError::PermissionDenied(_) => microchat_api::STATUS_PERMISSION_DENIED,
            RuntimeError::NotFound(_) => STATUS_NOT_FOUND,
            RuntimeError::Cancelled => STATUS_CANCELLED,
            RuntimeError::Unsupported(_) => STATUS_UNSUPPORTED,
            RuntimeError::Io(_) => STATUS_IO,
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            RuntimeError::PermissionDenied(m) => write!(f, "permission denied: {m}"),
            RuntimeError::NotFound(m) => write!(f, "not found: {m}"),
            RuntimeError::Cancelled => write!(f, "cancelled"),
            RuntimeError::Unsupported(m) => write!(f, "unsupported: {m}"),
            RuntimeError::Io(m) => write!(f, "io error: {m}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

pub struct RuntimeRequest<'a> {
    pub plugin_identity: &'a str,
    pub data_dir: &'a Path,
    pub capability: u32,
    pub payload: &'a [u8],
    pub cancel: &'a AtomicBool,
}

pub trait HostRuntime: Send + Sync {
    fn call(&self, request: RuntimeRequest<'_>) -> Result<Vec<u8>, RuntimeError>;
}

/// Default in-process host runtime. The model backend is a deterministic local
/// stub; HTTP supports plain `http://` requests; filesystem and storage are
/// scoped per plugin under the host data directory; terminal is permission
/// gated; secrets come from `data_dir/secrets` or `MICROCHAT_SECRET_*` env.
#[derive(Clone, Debug, Default)]
pub struct DefaultHostRuntime;

impl DefaultHostRuntime {
    pub fn new() -> Self {
        Self
    }

    fn parts(payload: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        decode_parts(payload).map_err(|e| e.to_string())
    }

    fn utf8_part(parts: &[Vec<u8>], idx: usize, name: &str) -> Result<String, String> {
        let part = parts
            .get(idx)
            .ok_or_else(|| format!("missing payload part '{name}'"))?;
        String::from_utf8(part.clone()).map_err(|_| format!("payload part '{name}' is not UTF-8"))
    }

    fn check_cancel(cancel: &AtomicBool) -> Result<(), RuntimeError> {
        if cancel.load(Ordering::SeqCst) {
            Err(RuntimeError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn model(payload: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>, RuntimeError> {
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        let (model, prompt) = match parts.len() {
            1 => (
                "default".to_string(),
                Self::utf8_part(&parts, 0, "prompt").map_err(RuntimeError::InvalidArgument)?,
            ),
            2 => (
                Self::utf8_part(&parts, 0, "model").map_err(RuntimeError::InvalidArgument)?,
                Self::utf8_part(&parts, 1, "prompt").map_err(RuntimeError::InvalidArgument)?,
            ),
            _ => {
                return Err(RuntimeError::InvalidArgument(
                    "model call expects [prompt] or [model, prompt]".into(),
                ))
            }
        };
        Self::check_cancel(cancel)?;
        Ok(format!("[model:{model}] {prompt}").into_bytes())
    }

    fn http(payload: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>, RuntimeError> {
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        if parts.len() < 2 || parts.len() > 3 {
            return Err(RuntimeError::InvalidArgument(
                "http call expects [method, url] or [method, url, body]".into(),
            ));
        }
        let method = Self::utf8_part(&parts, 0, "method").map_err(RuntimeError::InvalidArgument)?;
        let url = Self::utf8_part(&parts, 1, "url").map_err(RuntimeError::InvalidArgument)?;
        let body = parts.get(2).map(|b| b.as_slice()).unwrap_or(&[]);
        let method_ok = ["GET", "POST", "PUT", "DELETE", "HEAD"]
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&method));
        if !method_ok {
            return Err(RuntimeError::InvalidArgument(format!(
                "unsupported HTTP method {method}"
            )));
        }
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| RuntimeError::Unsupported("only plain http:// URLs are supported".into()))?;
        let (authority, path) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        if authority.is_empty() {
            return Err(RuntimeError::InvalidArgument("empty HTTP host".into()));
        }
        let addr = if authority.contains(':') {
            authority.to_string()
        } else {
            format!("{authority}:80")
        };
        let socket_addr = std::net::ToSocketAddrs::to_socket_addrs(&addr)
            .map_err(|e| RuntimeError::Io(format!("resolve {addr}: {e}")))?
            .next()
            .ok_or_else(|| RuntimeError::Io(format!("no address for {addr}")))?;
        Self::check_cancel(cancel)?;
        let mut stream = TcpStream::connect_timeout(&socket_addr, Duration::from_secs(5))
            .map_err(|e| RuntimeError::Io(format!("connect {addr}: {e}")))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .and_then(|_| stream.write_all(body))
            .map_err(|e| RuntimeError::Io(format!("write request: {e}")))?;
        let mut raw = Vec::new();
        (&mut stream)
            .take(4 * 1024 * 1024)
            .read_to_end(&mut raw)
            .map_err(|e| RuntimeError::Io(format!("read response: {e}")))?;
        Self::check_cancel(cancel)?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| RuntimeError::Io("malformed HTTP response".into()))?;
        let headers = String::from_utf8_lossy(&raw[..split]);
        let status_line = headers.lines().next().unwrap_or("");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let response_body = &raw[split + 4..];
        if (200..300).contains(&status) {
            Ok(response_body.to_vec())
        } else {
            Err(RuntimeError::Io(format!(
                "HTTP {status}: {}",
                String::from_utf8_lossy(response_body)
            )))
        }
    }

    fn plugin_root(data_dir: &Path, kind: &str, identity: &str) -> PathBuf {
        data_dir.join(kind).join(hex_encode(identity.as_bytes()))
    }

    fn safe_relative(path: &str) -> Result<PathBuf, RuntimeError> {
        if path.is_empty() {
            return Err(RuntimeError::InvalidArgument("empty path".into()));
        }
        let p = Path::new(path);
        let mut out = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::Normal(part) => out.push(part),
                _ => {
                    return Err(RuntimeError::InvalidArgument(
                        "path must be relative with no '..' components".into(),
                    ))
                }
            }
        }
        if out.as_os_str().is_empty() {
            return Err(RuntimeError::InvalidArgument("empty path".into()));
        }
        Ok(out)
    }

    fn filesystem(
        payload: &[u8],
        plugin_identity: &str,
        data_dir: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, RuntimeError> {
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        let op = Self::utf8_part(&parts, 0, "op").map_err(RuntimeError::InvalidArgument)?;
        let path = Self::utf8_part(&parts, 1, "path").map_err(RuntimeError::InvalidArgument)?;
        let relative = Self::safe_relative(&path)?;
        let root = Self::plugin_root(data_dir, "plugin-fs", plugin_identity);
        fs::create_dir_all(&root)
            .map_err(|e| RuntimeError::Io(format!("create plugin fs root: {e}")))?;
        let full = root.join(relative);
        Self::check_cancel(cancel)?;
        match op.as_str() {
            "read" => fs::read(&full)
                .map_err(|e| RuntimeError::Io(format!("read {}: {e}", path))),
            "write" => {
                let data = parts
                    .get(2)
                    .ok_or_else(|| RuntimeError::InvalidArgument("write requires data part".into()))?;
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| RuntimeError::Io(format!("create parent: {e}")))?;
                }
                fs::write(&full, data)
                    .map_err(|e| RuntimeError::Io(format!("write {}: {e}", path)))?;
                Ok(Vec::new())
            }
            "delete" => match fs::remove_file(&full) {
                Ok(()) => Ok(Vec::new()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(RuntimeError::Io(format!("delete {}: {e}", path))),
            },
            other => Err(RuntimeError::InvalidArgument(format!(
                "unknown filesystem op {other}"
            ))),
        }
    }

    fn terminal(payload: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>, RuntimeError> {
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        let command =
            Self::utf8_part(&parts, 0, "command").map_err(RuntimeError::InvalidArgument)?;
        Self::check_cancel(cancel)?;
        let output = Command::new("sh")
            .arg("-c")
            .arg(&command)
            .output()
            .map_err(|e| RuntimeError::Io(format!("spawn terminal command: {e}")))?;
        Self::check_cancel(cancel)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            let code = output
                .status
                .code()
                .or_else(|| output.status.signal())
                .unwrap_or(-1);
            Err(RuntimeError::Io(format!(
                "command failed ({code}): {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }

    fn secrets(
        payload: &[u8],
        data_dir: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, RuntimeError> {
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        let key = Self::utf8_part(&parts, 0, "key").map_err(RuntimeError::InvalidArgument)?;
        if key.is_empty() || key.contains('=') || key.contains('\n') {
            return Err(RuntimeError::InvalidArgument("invalid secret key".into()));
        }
        Self::check_cancel(cancel)?;
        let env_key: String = key
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        if let Ok(value) = std::env::var(format!("MICROCHAT_SECRET_{env_key}")) {
            return Ok(value.into_bytes());
        }
        let path = data_dir.join("secrets");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(RuntimeError::NotFound(format!("secret '{key}' not found")))
            }
            Err(e) => return Err(RuntimeError::Io(format!("read secrets: {e}"))),
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == key {
                    return Ok(v.trim().as_bytes().to_vec());
                }
            }
        }
        Err(RuntimeError::NotFound(format!("secret '{key}' not found")))
    }

    fn storage(
        payload: &[u8],
        plugin_identity: &str,
        data_dir: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, RuntimeError> {
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        let op = Self::utf8_part(&parts, 0, "op").map_err(RuntimeError::InvalidArgument)?;
        let key = Self::utf8_part(&parts, 1, "key").map_err(RuntimeError::InvalidArgument)?;
        if key.is_empty() || key.len() > 4096 {
            return Err(RuntimeError::InvalidArgument("invalid storage key".into()));
        }
        let root = Self::plugin_root(data_dir, "plugin-storage", plugin_identity);
        let file = root.join(sha256_hex(key.as_bytes()));
        Self::check_cancel(cancel)?;
        match op.as_str() {
            "get" => {
                let data = match fs::read(&file) {
                    Ok(d) => d,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Err(RuntimeError::NotFound(format!("storage key '{key}' not found")))
                    }
                    Err(e) => return Err(RuntimeError::Io(format!("read storage: {e}"))),
                };
                Ok(encode_parts(&[&data]))
            }
            "set" => {
                let value = parts
                    .get(2)
                    .ok_or_else(|| RuntimeError::InvalidArgument("set requires value part".into()))?;
                fs::create_dir_all(&root)
                    .map_err(|e| RuntimeError::Io(format!("create storage root: {e}")))?;
                let tmp = root.join(format!("{}.tmp", sha256_hex(key.as_bytes())));
                fs::write(&tmp, value)
                    .map_err(|e| RuntimeError::Io(format!("write storage: {e}")))?;
                fs::rename(&tmp, &file)
                    .map_err(|e| RuntimeError::Io(format!("commit storage: {e}")))?;
                Ok(Vec::new())
            }
            "delete" => match fs::remove_file(&file) {
                Ok(()) => Ok(Vec::new()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(RuntimeError::Io(format!("delete storage: {e}"))),
            },
            other => Err(RuntimeError::InvalidArgument(format!(
                "unknown storage op {other}"
            ))),
        }
    }
}

impl HostRuntime for DefaultHostRuntime {
    fn call(&self, request: RuntimeRequest<'_>) -> Result<Vec<u8>, RuntimeError> {
        DefaultHostRuntime::check_cancel(request.cancel)?;
        let result = match request.capability {
            HOST_CAP_MODEL => DefaultHostRuntime::model(request.payload, request.cancel),
            HOST_CAP_HTTP => DefaultHostRuntime::http(request.payload, request.cancel),
            HOST_CAP_FILESYSTEM => DefaultHostRuntime::filesystem(
                request.payload,
                request.plugin_identity,
                request.data_dir,
                request.cancel,
            ),
            HOST_CAP_TERMINAL => DefaultHostRuntime::terminal(request.payload, request.cancel),
            HOST_CAP_SECRETS => {
                DefaultHostRuntime::secrets(request.payload, request.data_dir, request.cancel)
            }
            HOST_CAP_STORAGE => DefaultHostRuntime::storage(
                request.payload,
                request.plugin_identity,
                request.data_dir,
                request.cancel,
            ),
            other => Err(RuntimeError::Unsupported(format!(
                "unknown host capability code {other}"
            ))),
        };
        if request.cancel.load(Ordering::SeqCst) {
            return Err(RuntimeError::Cancelled);
        }
        result
    }
}
