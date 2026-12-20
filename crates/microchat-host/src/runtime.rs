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
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static STORAGE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

    fn parse_http_headers(block: &[u8]) -> Result<Vec<(String, String)>, RuntimeError> {
        let text = std::str::from_utf8(block)
            .map_err(|_| RuntimeError::InvalidArgument("HTTP headers are not UTF-8".into()))?;
        let mut headers = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (name, value) = line.split_once(':').ok_or_else(|| {
                RuntimeError::InvalidArgument(format!("malformed HTTP header line: {line}"))
            })?;
            let name = name.trim();
            let value = value.trim();
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            {
                return Err(RuntimeError::InvalidArgument(format!(
                    "invalid HTTP header name: {name}"
                )));
            }
            if value.bytes().any(|b| b == b'\r' || b == b'\n' || b < 0x20) {
                return Err(RuntimeError::InvalidArgument(format!(
                    "invalid HTTP header value for {name}"
                )));
            }
            headers.push((name.to_string(), value.to_string()));
        }
        Ok(headers)
    }

    fn format_response_headers(response: &ureq::Response) -> String {
        let mut out = String::new();
        for name in response.headers_names() {
            if let Some(value) = response.header(&name) {
                if value.bytes().any(|b| b == b'\r' || b == b'\n') {
                    continue;
                }
                out.push_str(&name);
                out.push_str(": ");
                out.push_str(value);
                out.push('\n');
            }
        }
        out
    }

    fn read_http_body(
        response: ureq::Response,
        cancel: &AtomicBool,
        max_bytes: usize,
    ) -> Result<Vec<u8>, RuntimeError> {
        let mut reader = response.into_reader();
        let mut body = Vec::new();
        let mut buf = [0u8; 8192];
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            Self::check_cancel(cancel)?;
            if Instant::now() >= deadline {
                return Err(RuntimeError::Io("HTTP response timed out".into()));
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let remaining = max_bytes.saturating_sub(body.len());
                    if remaining == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n.min(remaining)]);
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if Instant::now() >= deadline {
                        return Err(RuntimeError::Io("HTTP response timed out".into()));
                    }
                }
                Err(e) => return Err(RuntimeError::Io(format!("read response: {e}"))),
            }
        }
        Self::check_cancel(cancel)?;
        Ok(body)
    }

    fn http(payload: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>, RuntimeError> {
        const MAX_HTTP_RESPONSE: usize = 16 * 1024 * 1024;
        let parts = Self::parts(payload).map_err(RuntimeError::InvalidArgument)?;
        let (method, url, headers, body, structured) = match parts.len() {
            2 | 3 => (
                Self::utf8_part(&parts, 0, "method").map_err(RuntimeError::InvalidArgument)?,
                Self::utf8_part(&parts, 1, "url").map_err(RuntimeError::InvalidArgument)?,
                Vec::new(),
                parts.get(2).map(|b| b.as_slice()).unwrap_or(&[]),
                false,
            ),
            4 => (
                Self::utf8_part(&parts, 0, "method").map_err(RuntimeError::InvalidArgument)?,
                Self::utf8_part(&parts, 1, "url").map_err(RuntimeError::InvalidArgument)?,
                Self::parse_http_headers(&parts[2])?,
                parts[3].as_slice(),
                true,
            ),
            _ => {
                return Err(RuntimeError::InvalidArgument(
                    "http call expects [method, url], [method, url, body], or [method, url, headers, body]"
                        .into(),
                ))
            }
        };
        let method_upper = method.to_ascii_uppercase();
        if !["GET", "POST", "PUT", "DELETE", "HEAD"]
            .iter()
            .any(|m| *m == method_upper)
        {
            return Err(RuntimeError::InvalidArgument(format!(
                "unsupported HTTP method {method}"
            )));
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(RuntimeError::InvalidArgument(
                "URL must start with http:// or https://".into(),
            ));
        }
        Self::check_cancel(cancel)?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build();
        let mut request = agent.request(&method_upper, &url);
        for (name, value) in &headers {
            request = request.set(name, value);
        }
        let outcome = if body.is_empty() && (method_upper == "GET" || method_upper == "HEAD") {
            request.call()
        } else {
            request.send_bytes(body)
        };
        Self::check_cancel(cancel)?;
        let result = match outcome {
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(_, response)) => Ok(response),
            Err(ureq::Error::Transport(error)) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(RuntimeError::Cancelled);
                }
                Err(RuntimeError::Io(format!("HTTP request failed: {error}")))
            }
        };
        let response = result?;
        let status = response.status();
        let headers_block = Self::format_response_headers(&response);
        let response_body = Self::read_http_body(response, cancel, MAX_HTTP_RESPONSE)?;
        if structured {
            let status_bytes = status.to_string();
            Ok(encode_parts(&[
                status_bytes.as_bytes(),
                headers_block.as_bytes(),
                &response_body,
            ]))
        } else if (200..300).contains(&status) {
            Ok(response_body)
        } else {
            Err(RuntimeError::Io(format!(
                "HTTP {status}: {}",
                String::from_utf8_lossy(&response_body)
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
        let mut command_builder = if cfg!(windows) {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").arg(&command);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(&command);
            cmd
        };
        let mut child = command_builder
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RuntimeError::Io(format!("spawn terminal command: {e}")))?;
        let stdout = child.stdout.take().map(|mut out| {
            thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = out.read_to_end(&mut bytes);
                bytes
            })
        });
        let stderr = child.stderr.take().map(|mut err| {
            thread::spawn(move || {
                let mut bytes = Vec::new();
                let _ = err.read_to_end(&mut bytes);
                bytes
            })
        });
        let status = loop {
            if cancel.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(handle) = stdout {
                    let _ = handle.join();
                }
                if let Some(handle) = stderr {
                    let _ = handle.join();
                }
                return Err(RuntimeError::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(handle) = stdout {
                        let _ = handle.join();
                    }
                    if let Some(handle) = stderr {
                        let _ = handle.join();
                    }
                    return Err(RuntimeError::Io(format!("wait terminal command: {e}")));
                }
            }
        };
        let output = stdout
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();
        let errors = stderr
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();
        if status.success() {
            Ok(output)
        } else {
            let code = status.code().unwrap_or(-1);
            Err(RuntimeError::Io(format!(
                "command failed ({code}): {}",
                String::from_utf8_lossy(&errors).trim()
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
                let tmp = root.join(format!(
                    "{}.{}.{}.tmp",
                    sha256_hex(key.as_bytes()),
                    std::process::id(),
                    STORAGE_TMP_COUNTER.fetch_add(1, Ordering::SeqCst)
                ));
                fs::write(&tmp, value)
                    .map_err(|e| RuntimeError::Io(format!("write storage: {e}")))?;
                if let Err(e) = fs::rename(&tmp, &file) {
                    let _ = fs::remove_file(&tmp);
                    return Err(RuntimeError::Io(format!("commit storage: {e}")));
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_dir(name: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn model_and_cancellation() {
        let cancel = AtomicBool::new(false);
        let prompt = encode_parts(&[b"prompt"]);
        assert_eq!(
            DefaultHostRuntime::model(&prompt, &cancel).unwrap(),
            b"[model:default] prompt"
        );
        let named = encode_parts(&[b"custom", b"hello"]);
        assert_eq!(
            DefaultHostRuntime::model(&named, &cancel).unwrap(),
            b"[model:custom] hello"
        );
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(
            DefaultHostRuntime::model(&prompt, &cancel),
            Err(RuntimeError::Cancelled)
        );
    }

    #[test]
    fn filesystem_storage_and_secrets_are_scoped() {
        let dir = test_dir("runtime_scoped");
        let cancel = AtomicBool::new(false);
        let write = encode_parts(&[b"write", b"dir/file.txt", b"data"]);
        DefaultHostRuntime::filesystem(&write, "plugin.one", &dir, &cancel).unwrap();
        let read = encode_parts(&[b"read", b"dir/file.txt"]);
        assert_eq!(
            DefaultHostRuntime::filesystem(&read, "plugin.one", &dir, &cancel).unwrap(),
            b"data"
        );
        let escape = encode_parts(&[b"read", b"../escape"]);
        assert!(matches!(
            DefaultHostRuntime::filesystem(&escape, "plugin.one", &dir, &cancel),
            Err(RuntimeError::InvalidArgument(_))
        ));
        let delete = encode_parts(&[b"delete", b"dir/file.txt"]);
        DefaultHostRuntime::filesystem(&delete, "plugin.one", &dir, &cancel).unwrap();

        let set = encode_parts(&[b"set", b"key", b"value"]);
        DefaultHostRuntime::storage(&set, "plugin.one", &dir, &cancel).unwrap();
        let get = encode_parts(&[b"get", b"key"]);
        let encoded = DefaultHostRuntime::storage(&get, "plugin.one", &dir, &cancel).unwrap();
        assert_eq!(decode_parts(&encoded).unwrap()[0], b"value");
        let del = encode_parts(&[b"delete", b"key"]);
        DefaultHostRuntime::storage(&del, "plugin.one", &dir, &cancel).unwrap();
        assert!(matches!(
            DefaultHostRuntime::storage(&get, "plugin.one", &dir, &cancel),
            Err(RuntimeError::NotFound(_))
        ));

        let key = format!("microchat_runtime_test_{}", std::process::id());
        fs::write(dir.join("secrets"), format!("{key} = abc123\n")).unwrap();
        let get_secret = encode_parts(&[key.as_bytes()]);
        assert_eq!(
            DefaultHostRuntime::secrets(&get_secret, &dir, &cancel).unwrap(),
            b"abc123"
        );
        let missing = encode_parts(&[b"missing_secret"]);
        assert!(matches!(
            DefaultHostRuntime::secrets(&missing, &dir, &cancel),
            Err(RuntimeError::NotFound(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn terminal_reports_output_and_failure() {
        let cancel = AtomicBool::new(false);
        let (ok_command, fail_command): (&[u8], &[u8]) = if cfg!(windows) {
            (b"echo hello", b"echo oops 1>&2 & exit /b 3")
        } else {
            (b"printf hello", b"echo oops >&2; exit 3")
        };
        let ok = encode_parts(&[ok_command]);
        let output = DefaultHostRuntime::terminal(&ok, &cancel).unwrap();
        assert_eq!(String::from_utf8_lossy(&output).trim(), "hello");
        let fail = encode_parts(&[fail_command]);
        let err = DefaultHostRuntime::terminal(&fail, &cancel).unwrap_err();
        match err {
            RuntimeError::Io(message) => {
                assert!(message.contains("3"));
                assert!(message.contains("oops"));
            }
            other => panic!("expected io error, got {other:?}"),
        }
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            DefaultHostRuntime::terminal(&ok, &cancelled),
            Err(RuntimeError::Cancelled)
        );
    }

    #[test]
    fn http_get_round_trip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .unwrap();
        });
        let cancel = AtomicBool::new(false);
        let url = format!("http://{addr}/test");
        let payload = encode_parts(&[b"GET", url.as_bytes()]);
        let response = DefaultHostRuntime::http(&payload, &cancel).unwrap();
        assert_eq!(response, b"ok");
        server.join().unwrap();
    }

    #[test]
    fn http_structured_request_sends_headers_and_reports_status() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                    let headers = String::from_utf8_lossy(&raw[..split]).to_lowercase();
                    if headers.contains("content-length: 4") && raw.len() >= split + 4 + 4 {
                        break;
                    }
                }
            }
            let request = String::from_utf8_lossy(&raw);
            assert!(request.contains("Authorization: Bearer test-token"));
            assert!(request.ends_with("body"));
            stream
                .write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nX-Test: yes\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .unwrap();
        });
        let cancel = AtomicBool::new(false);
        let url = format!("http://{addr}/v1/test");
        let headers = b"Authorization: Bearer test-token\nContent-Type: application/json";
        let payload = encode_parts(&[b"POST", url.as_bytes(), headers, b"body"]);
        let response = DefaultHostRuntime::http(&payload, &cancel).unwrap();
        let parts = decode_parts(&response).unwrap();
        assert_eq!(parts[0], b"201");
        let response_headers = String::from_utf8_lossy(&parts[1]).to_lowercase();
        assert!(response_headers.contains("content-type: application/json"));
        assert!(response_headers.contains("x-test: yes"));
        assert_eq!(parts[2], b"{}");
        server.join().unwrap();

        let bad = encode_parts(&[b"GET", url.as_bytes(), b"Bad Header: x", b""]);
        assert!(matches!(
            DefaultHostRuntime::http(&bad, &cancel),
            Err(RuntimeError::InvalidArgument(_))
        ));
    }

    #[test]
    fn http_structured_non_2xx_returns_status_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                stream
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 7\r\nConnection: close\r\n\r\ndenied!",
                    )
                    .unwrap();
            }
        });
        let cancel = AtomicBool::new(false);
        let url = format!("http://{addr}/v1/denied");
        let payload = encode_parts(&[b"GET", url.as_bytes(), b"", b""]);
        let response = DefaultHostRuntime::http(&payload, &cancel).unwrap();
        let parts = decode_parts(&response).unwrap();
        assert_eq!(parts[0], b"401");
        assert_eq!(parts[2], b"denied!");

        let legacy = encode_parts(&[b"GET", url.as_bytes()]);
        let error = DefaultHostRuntime::http(&legacy, &cancel).unwrap_err();
        assert!(error.to_string().contains("HTTP 401"));
        server.join().unwrap();
    }
}
