//! Slash-command and file-path completion for the microtui prompt.

use microchat_sdk::{UiCommandInfo, UiProviderKeyInfo};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    Command,
    ProviderKey,
    Directory,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionCandidate {
    /// Text that replaces the current token when inserted.
    pub replacement: String,
    /// Human-readable path or command shown in the completion list.
    pub display: String,
    pub description: String,
    pub kind: CompletionKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionResult {
    pub token_start: usize,
    pub token_end: usize,
    pub candidates: Vec<CompletionCandidate>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TokenSpan {
    start: usize,
    end: usize,
    raw: String,
}

fn scan_tokens(chars: &[char]) -> Vec<TokenSpan> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        while i < chars.len() {
            let ch = chars[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if let Some(q) = quote {
                if q == '\'' {
                    if ch == '\'' {
                        quote = None;
                    }
                    i += 1;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    i += 1;
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match ch {
                '\\' => {
                    escaped = true;
                    i += 1;
                }
                '\'' | '"' => {
                    quote = Some(ch);
                    i += 1;
                }
                ch if ch.is_whitespace() => break,
                _ => i += 1,
            }
        }
        spans.push(TokenSpan {
            start,
            end: i,
            raw: chars[start..i].iter().collect(),
        });
    }
    spans
}

fn token_range_at_cursor(chars: &[char], cursor: usize) -> (usize, usize, Option<TokenSpan>) {
    let cursor = cursor.min(chars.len());
    for span in scan_tokens(chars) {
        if cursor >= span.start && cursor <= span.end {
            let start = span.start;
            let end = span.end;
            return (start, end, Some(span));
        }
    }
    (cursor, cursor, None)
}

fn token_plain(raw: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '\'' {
                if ch == '\'' {
                    quote = None;
                } else {
                    out.push(ch);
                }
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == q {
                quote = None;
            } else {
                out.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' => quote = Some(ch),
            _ => out.push(ch),
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

fn escape_token(token: &str) -> String {
    let mut out = String::new();
    for ch in token.chars() {
        let needs_escape = ch.is_whitespace()
            || matches!(
                ch,
                '\\' | '\''
                    | '"'
                    | '$'
                    | '`'
                    | ';'
                    | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '#'
                    | '!'
            );
        if needs_escape {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn resolve_directory(typed_dir: &str, cwd: &Path) -> Option<PathBuf> {
    if typed_dir.is_empty() {
        return Some(cwd.to_path_buf());
    }
    if let Some(rest) = typed_dir.strip_prefix("~/") {
        return home_dir().map(|home| home.join(rest));
    }
    if typed_dir == "~/" {
        return home_dir();
    }
    let path = Path::new(typed_dir);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(cwd.join(path))
    }
}

fn command_completions(prefix: &str, commands: &[UiCommandInfo]) -> Vec<CompletionCandidate> {
    let mut candidates: Vec<_> = commands
        .iter()
        .filter(|cmd| cmd.name.starts_with(prefix))
        .map(|cmd| CompletionCandidate {
            replacement: cmd.name.clone(),
            display: cmd.name.clone(),
            description: if cmd.args.is_empty() {
                cmd.description.clone()
            } else {
                format!("{} — {}", cmd.args, cmd.description)
            },
            kind: CompletionKind::Command,
        })
        .collect();
    candidates.sort_by(|a, b| a.display.cmp(&b.display));
    candidates
}

fn path_completions(
    raw_token: &str,
    cwd: &Path,
) -> Vec<CompletionCandidate> {
    let plain = token_plain(raw_token);
    if plain == "~" {
        if let Some(home) = home_dir() {
            if home.is_dir() {
                return vec![CompletionCandidate {
                    replacement: "~/".to_string(),
                    display: "~/".to_string(),
                    description: "home directory".to_string(),
                    kind: CompletionKind::Directory,
                }];
            }
        }
        return Vec::new();
    }

    let (typed_dir, file_prefix) = match plain.rfind('/') {
        Some(index) => (&plain[..=index], &plain[index + 1..]),
        None => ("", plain.as_str()),
    };
    let Some(base_dir) = resolve_directory(typed_dir, cwd) else {
        return Vec::new();
    };
    let Ok(read_dir) = fs::read_dir(&base_dir) else {
        return Vec::new();
    };

    let mut matches: Vec<(String, CompletionCandidate)> = Vec::new();
    for entry in read_dir.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !file_prefix.starts_with('.') && name.starts_with('.') {
            continue;
        }
        if !name.starts_with(file_prefix) {
            continue;
        }
        let is_dir = fs::metadata(entry.path())
            .map(|meta| meta.is_dir())
            .unwrap_or(false);
        let suffix = if is_dir { "/" } else { "" };
        let plain_replacement = format!("{typed_dir}{name}{suffix}");
        let candidate = CompletionCandidate {
            replacement: escape_token(&plain_replacement),
            display: plain_replacement,
            description: if is_dir { "directory" } else { "file" }.to_string(),
            kind: if is_dir {
                CompletionKind::Directory
            } else {
                CompletionKind::File
            },
        };
        matches.push((name.to_string(), candidate));
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    matches.into_iter().map(|(_, candidate)| candidate).collect()
}

fn provider_key_completions(
    prefix: &str,
    provider_keys: &[UiProviderKeyInfo],
) -> Vec<CompletionCandidate> {
    let mut candidates: Vec<_> = provider_keys
        .iter()
        .filter(|info| info.key.starts_with(prefix))
        .map(|info| {
            let display_name = info.display_name.trim();
            let label = if display_name.is_empty() {
                "stored key"
            } else {
                display_name
            };
            let status = if info.configured {
                "key set"
            } else {
                "key missing"
            };
            CompletionCandidate {
                replacement: info.key.clone(),
                display: info.key.clone(),
                description: format!("{label} — {status}"),
                kind: CompletionKind::ProviderKey,
            }
        })
        .collect();
    candidates.sort_by(|a, b| a.display.cmp(&b.display));
    candidates
}

pub fn compute_completions(
    input: &str,
    cursor: usize,
    commands: &[UiCommandInfo],
    provider_keys: &[UiProviderKeyInfo],
    cwd: &Path,
) -> CompletionResult {
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let (start, end, span) = token_range_at_cursor(&chars, cursor);
    let spans = scan_tokens(&chars);

    let is_command_token = in_first_token(input, &span, cursor);
    let key_command = spans
        .first()
        .is_some_and(|first| first.start == 0 && first.raw == "/key");
    let candidates = if is_command_token {
        let prefix = span
            .as_ref()
            .map(|span| span.raw.as_str())
            .unwrap_or("");
        command_completions(prefix, commands)
    } else if key_command {
        let argument = spans.get(1);
        let prefix = match argument {
            Some(arg) if span.as_ref().is_some_and(|s| s.start == arg.start) => {
                Some(token_plain(&arg.raw))
            }
            Some(arg) if cursor < arg.start => Some(String::new()),
            None if cursor > spans[0].end => Some(String::new()),
            _ => None,
        };
        match prefix {
            Some(prefix) => provider_key_completions(&prefix, provider_keys),
            None => Vec::new(),
        }
    } else {
        let raw = span.as_ref().map(|span| span.raw.as_str()).unwrap_or("");
        path_completions(raw, cwd)
    };
    CompletionResult {
        token_start: start,
        token_end: end,
        candidates,
    }
}

fn in_first_token(input: &str, span: &Option<TokenSpan>, cursor: usize) -> bool {
    if !input.starts_with('/') || cursor == 0 {
        return false;
    }
    match span {
        Some(span) => span.start == 0 && cursor <= span.end,
        None => false,
    }
}

pub fn longest_common_prefix(candidates: &[CompletionCandidate]) -> String {
    let Some(first) = candidates.first() else {
        return String::new();
    };
    let first: Vec<char> = first.replacement.chars().collect();
    let mut prefix_len = first.len();
    for candidate in &candidates[1..] {
        let chars: Vec<char> = candidate.replacement.chars().collect();
        prefix_len = prefix_len.min(chars.len());
        for (i, ch) in chars.iter().enumerate().take(prefix_len) {
            if *ch != first[i] {
                prefix_len = i;
                break;
            }
        }
    }
    first[..prefix_len].iter().collect()
}

pub fn apply_replacement(
    chars: &[char],
    start: usize,
    end: usize,
    replacement: &str,
) -> (Vec<char>, usize) {
    let start = start.min(chars.len());
    let end = end.min(chars.len()).max(start);
    let mut out = Vec::with_capacity(chars.len() + replacement.chars().count());
    out.extend_from_slice(&chars[..start]);
    out.extend(replacement.chars());
    let cursor = out.len();
    out.extend_from_slice(&chars[end..]);
    (out, cursor)
}

pub fn completion_suffix(kind: CompletionKind) -> &'static str {
    match kind {
        CompletionKind::File | CompletionKind::ProviderKey => " ",
        CompletionKind::Directory | CompletionKind::Command => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_cwd(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("microtui-completion-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("alps")).unwrap();
        fs::create_dir_all(dir.join("alpine")).unwrap();
        fs::write(dir.join("alpha.txt"), "a").unwrap();
        fs::write(dir.join("beta.txt"), "b").unwrap();
        fs::write(dir.join("my file.txt"), "c").unwrap();
        fs::write(dir.join(".hidden"), "d").unwrap();
        fs::write(dir.join("alps/peak.txt"), "e").unwrap();
        dir
    }

    fn commands() -> Vec<UiCommandInfo> {
        vec![
            UiCommandInfo {
                name: "/help".into(),
                args: String::new(),
                description: "show this help".into(),
            },
            UiCommandInfo {
                name: "/plugins".into(),
                args: String::new(),
                description: "show plugin files".into(),
            },
            UiCommandInfo {
                name: "/deny".into(),
                args: "<name|hash>".into(),
                description: "deny a plugin".into(),
            },
            UiCommandInfo {
                name: "/disable".into(),
                args: "<name>".into(),
                description: "disable a plugin".into(),
            },
        ]
    }

    fn provider_keys() -> Vec<UiProviderKeyInfo> {
        vec![
            UiProviderKeyInfo {
                key: "anthropic".into(),
                provider_id: "anthropic".into(),
                display_name: "Anthropic".into(),
                configured: true,
            },
            UiProviderKeyInfo {
                key: "opencode-go".into(),
                provider_id: "opencode-go".into(),
                display_name: "OpenCode Go".into(),
                configured: true,
            },
            UiProviderKeyInfo {
                key: "openrouter".into(),
                provider_id: "openrouter".into(),
                display_name: String::new(),
                configured: false,
            },
        ]
    }

    #[test]
    fn completes_slash_commands_in_first_token() {
        let cwd = test_cwd("commands");
        let result = compute_completions("/pl", 3, &commands(), &provider_keys(), &cwd);
        assert_eq!(result.token_start, 0);
        assert_eq!(result.token_end, 3);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].replacement, "/plugins");
        assert_eq!(result.candidates[0].kind, CompletionKind::Command);

        let result = compute_completions("/d", 2, &commands(), &provider_keys(), &cwd);
        let names: Vec<_> = result
            .candidates
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(names, vec!["/deny", "/disable"]);

        let result = compute_completions("/plugins ", 9, &commands(), &provider_keys(), &cwd);
        assert!(result.candidates.iter().all(|c| c.kind != CompletionKind::Command));
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn completes_provider_keys_for_key_command_argument() {
        let cwd = test_cwd("provider-keys");
        let keys = provider_keys();

        let result = compute_completions("/key ", 5, &commands(), &keys, &cwd);
        assert_eq!(result.token_start, 5);
        assert_eq!(result.token_end, 5);
        let names: Vec<_> = result
            .candidates
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(names, vec!["anthropic", "opencode-go", "openrouter"]);
        assert!(result
            .candidates
            .iter()
            .all(|c| c.kind == CompletionKind::ProviderKey));
        assert_eq!(result.candidates[1].description, "OpenCode Go — key set");
        assert_eq!(result.candidates[2].description, "stored key — key missing");

        let result = compute_completions("/key op", 7, &commands(), &keys, &cwd);
        assert_eq!(result.token_start, 5);
        assert_eq!(result.token_end, 7);
        let names: Vec<_> = result
            .candidates
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(names, vec!["opencode-go", "openrouter"]);
        assert!(result
            .candidates
            .iter()
            .all(|c| c.kind == CompletionKind::ProviderKey));
        assert_eq!(result.candidates[0].replacement, "opencode-go");

        let result = compute_completions("/key z", 7, &commands(), &keys, &cwd);
        assert!(result.candidates.is_empty());
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn completes_paths_directories_and_skips_hidden_files() {
        let cwd = test_cwd("paths");
        let result = compute_completions("al", 2, &commands(), &provider_keys(), &cwd);
        let names: Vec<_> = result
            .candidates
            .iter()
            .map(|c| c.display.as_str())
            .collect();
        assert_eq!(names, vec!["alpha.txt", "alpine/", "alps/"]);
        assert_eq!(result.candidates[0].kind, CompletionKind::File);
        assert_eq!(result.candidates[1].kind, CompletionKind::Directory);
        assert_eq!(result.candidates[1].replacement, "alpine/");

        let result = compute_completions(".h", 2, &commands(), &provider_keys(), &cwd);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].replacement, ".hidden");

        let result = compute_completions("alps/", 5, &commands(), &provider_keys(), &cwd);
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.candidates[0].replacement, "alps/peak.txt");

        let result = compute_completions("missing", 7, &commands(), &provider_keys(), &cwd);
        assert!(result.candidates.is_empty());
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn completes_later_path_tokens_and_respects_cursor() {
        let cwd = test_cwd("cursor");
        let input = "read alpha.txt now";
        let result = compute_completions(input, 9, &commands(), &provider_keys(), &cwd);
        assert_eq!(result.token_start, 5);
        assert_eq!(result.token_end, 14);
        assert_eq!(result.candidates.len(), 1);

        let chars: Vec<char> = input.chars().collect();
        let (new_chars, cursor) = apply_replacement(
            &chars,
            result.token_start,
            result.token_end,
            &result.candidates[0].replacement,
        );
        let new_input: String = new_chars.iter().collect();
        assert_eq!(new_input, "read alpha.txt now");
        assert_eq!(cursor, "read alpha.txt".chars().count());
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn escapes_spaces_in_path_tokens() {
        let cwd = test_cwd("spaces");
        let result = compute_completions("my\\ f", 5, &commands(), &provider_keys(), &cwd);
        let joined = longest_common_prefix(&result.candidates);
        assert_eq!(joined, "my\\ file.txt");
        assert_eq!(result.candidates[0].display, "my file.txt");
        assert_eq!(result.candidates[0].replacement, "my\\ file.txt");
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn longest_common_prefix_and_completion_suffix() {
        let candidates = vec![
            CompletionCandidate {
                replacement: "alps/".into(),
                display: "alps/".into(),
                description: String::new(),
                kind: CompletionKind::Directory,
            },
            CompletionCandidate {
                replacement: "alpha.txt".into(),
                display: "alpha.txt".into(),
                description: String::new(),
                kind: CompletionKind::File,
            },
        ];
        assert_eq!(longest_common_prefix(&candidates), "alp");
        assert_eq!(completion_suffix(CompletionKind::File), " ");
        assert_eq!(completion_suffix(CompletionKind::Directory), "");
        assert_eq!(completion_suffix(CompletionKind::ProviderKey), " ");
    }
}
