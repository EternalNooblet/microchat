//! Persisted host approval/denial and disabled records.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("odd hex length".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex".to_string())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex".to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Approved,
    Denied,
}

#[derive(Clone, Debug, Default)]
pub struct PersistedState {
    pub decisions: HashMap<String, Decision>,
    pub enabled: HashSet<String>,
    pub disabled: HashSet<String>,
}

impl PersistedState {
    pub fn state_path(data_dir: &Path) -> PathBuf {
        data_dir.join("state.tsv")
    }

    pub fn load(data_dir: &Path) -> io::Result<Self> {
        let path = Self::state_path(data_dir);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut state = Self::default();
        let mut lines = text.lines();
        match lines.next() {
            Some("microchat-state-v1") => {}
            Some(other) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported state header: {other}"),
                ))
            }
            None => return Ok(state),
        }
        for (lineno, line) in lines.enumerate() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            let bad = || {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("malformed state line {}", lineno + 2),
                )
            };
            match fields.first().copied() {
                Some(action @ ("approved" | "denied")) if fields.len() == 2 => {
                    let decision = if action == "approved" {
                        Decision::Approved
                    } else {
                        Decision::Denied
                    };
                    let hash_bytes = hex_decode(fields[1]).map_err(|_| bad())?;
                    let hash = String::from_utf8(hash_bytes).map_err(|_| bad())?;
                    state.decisions.insert(hash, decision);
                }
                Some("enabled") if fields.len() == 2 => {
                    let identity_bytes = hex_decode(fields[1]).map_err(|_| bad())?;
                    let identity = String::from_utf8(identity_bytes).map_err(|_| bad())?;
                    state.enabled.insert(identity);
                }
                Some("disabled") if fields.len() == 2 => {
                    let identity_bytes = hex_decode(fields[1]).map_err(|_| bad())?;
                    let identity = String::from_utf8(identity_bytes).map_err(|_| bad())?;
                    state.disabled.insert(identity);
                }
                _ => return Err(bad()),
            }
        }
        Ok(state)
    }

    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        fs::create_dir_all(data_dir)?;
        let mut out = String::from("microchat-state-v1\n");
        let mut decisions: Vec<_> = self.decisions.iter().collect();
        decisions.sort_by(|a, b| a.0.cmp(b.0));
        for (hash, decision) in decisions {
            let dec = match decision {
                Decision::Approved => "approved",
                Decision::Denied => "denied",
            };
            out.push_str(&format!("{dec}\t{}\n", hex_encode(hash.as_bytes())));
        }
        let mut enabled: Vec<_> = self.enabled.iter().collect();
        enabled.sort();
        for identity in enabled {
            out.push_str(&format!("enabled\t{}\n", hex_encode(identity.as_bytes())));
        }
        let mut disabled: Vec<_> = self.disabled.iter().collect();
        disabled.sort();
        for identity in disabled {
            out.push_str(&format!("disabled\t{}\n", hex_encode(identity.as_bytes())));
        }
        let path = Self::state_path(data_dir);
        let tmp = data_dir.join(format!("state.tsv.{}.tmp", std::process::id()));
        fs::write(&tmp, out.as_bytes())?;
        match fs::rename(&tmp, &path) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }
}

pub fn secret_path(data_dir: &Path) -> PathBuf {
    data_dir.join("secrets")
}

pub fn valid_secret_key(key: &str) -> bool {
    !key.is_empty()
        && !key.eq_ignore_ascii_case("null")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn read_secret_keys(data_dir: &Path) -> io::Result<Vec<String>> {
    let text = match fs::read_to_string(secret_path(data_dir)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut keys = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, _)) = line.split_once('=') {
            let key = key.trim();
            if !key.is_empty() && !keys.iter().any(|existing| existing == key) {
                keys.push(key.to_string());
            }
        }
    }
    keys.sort();
    Ok(keys)
}

pub fn write_secret(data_dir: &Path, key: &str, value: &str) -> io::Result<()> {
    if !valid_secret_key(key) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid secret key",
        ));
    }
    let value = value.trim();
    if value.is_empty() || value.bytes().any(|b| b.is_ascii_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid secret value",
        ));
    }
    fs::create_dir_all(data_dir)?;
    let path = secret_path(data_dir);
    let existing = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut out = String::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            if !line.is_empty() {
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }
        if let Some((existing_key, _)) = trimmed.split_once('=') {
            if existing_key.trim() == key {
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&format!("{key} = {value}\n"));
    let tmp = data_dir.join(format!("secrets.{}.tmp", std::process::id()));
    fs::write(&tmp, out.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_write_preserves_other_entries_and_lists_keys_only() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        let dir = root.join(format!("secrets-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write_secret(&dir, "opencode-go", "synthetic-one").unwrap();
        write_secret(&dir, "commandcode-goat", "synthetic-two").unwrap();
        write_secret(&dir, "opencode-go", "synthetic-three").unwrap();
        let keys = read_secret_keys(&dir).unwrap();
        assert_eq!(keys, vec!["commandcode-goat".to_string(), "opencode-go".into()]);
        let text = fs::read_to_string(secret_path(&dir)).unwrap();
        assert_eq!(text.matches("opencode-go").count(), 1);
        assert!(!text.contains("synthetic-one"));
        assert!(text.contains("synthetic-three"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trip() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        let dir = root.join(format!("state-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut st = PersistedState::default();
        st.decisions.insert("abc123".into(), Decision::Approved);
        st.decisions.insert("deadbeef".into(), Decision::Denied);
        st.enabled.insert("example.enabled".into());
        st.disabled.insert("example.plugin".into());
        st.save(&dir).unwrap();
        let loaded = PersistedState::load(&dir).unwrap();
        assert_eq!(loaded.decisions, st.decisions);
        assert_eq!(loaded.enabled, st.enabled);
        assert_eq!(loaded.disabled, st.disabled);
        let _ = fs::remove_dir_all(&dir);
    }
}
