use microchat_api::format_bits;
use microchat_host::{
    ConsentStatus, DeleteOutcome, FsEvent, Manager, ManagerConfig, PluginFileView, SourceStatus,
};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CONSENT_PROMPT: &str = "Accept [y] / Deny [n] / later [Enter]: ";

struct CommandSpec {
    name: &'static str,
    args: &'static str,
    description: &'static str,
}

const COMMANDS: &[CommandSpec] = &[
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
        name: "/quit",
        args: "",
        description: "exit",
    },
];

#[derive(Clone, Copy)]
enum Key {
    Char(char),
    Backspace,
    Tab,
    Enter,
    Escape,
    CtrlC,
    CtrlD,
}

enum UiEvent {
    Line(Option<String>),
    Fs(FsEvent),
    Key(Key),
}

struct TerminalGuard {
    original: libc::termios,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
            raw.c_iflag &= !(libc::ICRNL | libc::IXON);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { original })
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

fn usage() {
    println!(
        "microchat - native AI harness host\n\
         \n\
         USAGE:\n\
         \x20 microchat [--plugins-dir DIR] [--data-dir DIR]\n\
         \n\
         ENVIRONMENT:\n\
         \x20 MICROCHAT_PLUGINS_DIR   default ./plugins\n\
         \x20 MICROCHAT_DATA_DIR      default ./microchat-data\n\
         \n\
         Plain text at the prompt goes to enabled chat plugins.\n\
         Type /help at the prompt for host commands.\n\
         The host kernel owns only plugin consent/management and routing.\n\
         Chat and other user features are plugins."
    );
}

fn command_usage(spec: &CommandSpec) -> String {
    if spec.args.is_empty() {
        spec.name.to_string()
    } else {
        format!("{} {}", spec.name, spec.args)
    }
}

fn print_help() {
    println!("Commands:");
    for spec in COMMANDS {
        println!("  {:<24} {}", command_usage(spec), spec.description);
    }
    println!("Plain text is sent to enabled chat plugins.");
}

fn completion_eligible(buffer: &str) -> bool {
    buffer.starts_with('/') && !buffer.chars().any(char::is_whitespace)
}

fn completion_matches(buffer: &str) -> Vec<&'static CommandSpec> {
    if !completion_eligible(buffer) {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(buffer))
        .collect()
}

fn display_width(text: &str) -> usize {
    text.chars().filter(|ch| !ch.is_control()).count()
}

struct LineEditor {
    buffer: String,
    completion_open: bool,
    confirm_exit: bool,
    drawn_extra: usize,
}

impl LineEditor {
    fn new() -> Self {
        Self {
            buffer: String::new(),
            completion_open: false,
            confirm_exit: false,
            drawn_extra: 0,
        }
    }

    fn extra_lines(&self, consent_active: bool) -> Vec<String> {
        if self.confirm_exit {
            return vec![
                "  Exit microchat? Press Ctrl-C or Ctrl-D again to exit, Esc to cancel.".to_string(),
            ];
        }
        if consent_active || !self.completion_open {
            return Vec::new();
        }
        let matches = completion_matches(&self.buffer);
        if matches.is_empty() {
            return vec!["  No matching commands".to_string()];
        }
        matches
            .iter()
            .map(|spec| format!("  {:<24} {}", command_usage(spec), spec.description))
            .collect()
    }

    fn clear_block(&mut self) {
        let mut out = String::from("\r");
        if self.drawn_extra > 0 {
            out.push_str(&format!("\x1b[{}A", self.drawn_extra));
        }
        out.push_str("\x1b[J");
        print!("{out}");
        let _ = io::stdout().flush();
        self.drawn_extra = 0;
    }

    fn redraw(&mut self, consent_active: bool) {
        let prompt = if consent_active {
            CONSENT_PROMPT
        } else {
            "> "
        };
        let extras = self.extra_lines(consent_active);
        let mut out = String::from("\r");
        if self.drawn_extra > 0 {
            out.push_str(&format!("\x1b[{}A", self.drawn_extra));
        }
        out.push_str("\x1b[J");
        out.push_str(prompt);
        out.push_str(&self.buffer);
        for line in &extras {
            out.push('\n');
            out.push_str(line);
        }
        let count = extras.len();
        if count > 0 {
            out.push_str(&format!("\x1b[{}A", count));
            out.push('\r');
            let column = display_width(prompt) + display_width(&self.buffer);
            if column > 0 {
                out.push_str(&format!("\x1b[{}C", column));
            }
        }
        print!("{out}");
        let _ = io::stdout().flush();
        self.drawn_extra = count;
    }

    fn take_buffer(&mut self) -> String {
        self.completion_open = false;
        std::mem::take(&mut self.buffer)
    }

    fn reset_for_prompt_change(&mut self) {
        self.buffer.clear();
        self.completion_open = false;
        self.confirm_exit = false;
    }
}

fn read_raw_byte(pending: &mut VecDeque<u8>) -> Option<u8> {
    if let Some(byte) = pending.pop_front() {
        return Some(byte);
    }
    loop {
        let mut byte: u8 = 0;
        let read = unsafe {
            libc::read(
                libc::STDIN_FILENO,
                &mut byte as *mut u8 as *mut libc::c_void,
                1,
            )
        };
        if read == 1 {
            return Some(byte);
        }
        if read == 0 {
            return None;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return None;
    }
}

fn input_ready(pending: &VecDeque<u8>, timeout_ms: i32) -> bool {
    if !pending.is_empty() {
        return true;
    }
    let mut pollfd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
    ready > 0 && (pollfd.revents & libc::POLLIN) != 0
}

fn next_tty_key(pending: &mut VecDeque<u8>) -> Option<Key> {
    loop {
        let byte = read_raw_byte(pending)?;
        match byte {
            0x03 => return Some(Key::CtrlC),
            0x04 => return Some(Key::CtrlD),
            b'\t' => return Some(Key::Tab),
            b'\r' | b'\n' => return Some(Key::Enter),
            0x7f | 0x08 => return Some(Key::Backspace),
            0x1b => {
                if !input_ready(pending, 25) {
                    return Some(Key::Escape);
                }
                let Some(second) = read_raw_byte(pending) else {
                    return Some(Key::Escape);
                };
                if second == b'[' || second == b'O' {
                    while let Some(next) = read_raw_byte(pending) {
                        if (0x40..=0x7e).contains(&next) {
                            break;
                        }
                    }
                    continue;
                }
                pending.push_front(second);
                return Some(Key::Escape);
            }
            0x00..=0x1f => continue,
            0x20..=0x7e => return Some(Key::Char(byte as char)),
            _ => {
                let extra = if byte & 0b1110_0000 == 0b1100_0000 {
                    1
                } else if byte & 0b1111_0000 == 0b1110_0000 {
                    2
                } else if byte & 0b1111_1000 == 0b1111_0000 {
                    3
                } else {
                    0
                };
                if extra == 0 {
                    continue;
                }
                let mut bytes = vec![byte];
                let mut complete = true;
                for _ in 0..extra {
                    match read_raw_byte(pending) {
                        Some(next) => bytes.push(next),
                        None => {
                            complete = false;
                            break;
                        }
                    }
                }
                if !complete {
                    return None;
                }
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    if let Some(ch) = text.chars().next() {
                        return Some(Key::Char(ch));
                    }
                }
                continue;
            }
        }
    }
}

fn tty_input_loop(tx: mpsc::Sender<UiEvent>) {
    let mut pending = VecDeque::new();
    loop {
        match next_tty_key(&mut pending) {
            Some(key) => {
                if tx.send(UiEvent::Key(key)).is_err() {
                    break;
                }
            }
            None => {
                let _ = tx.send(UiEvent::Line(None));
                break;
            }
        }
    }
}

fn line_input_loop(tx: mpsc::Sender<UiEvent>) {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                let _ = tx.send(UiEvent::Line(None));
                break;
            }
            Ok(_) => {
                let line = line.trim_end_matches(['\n', '\r']).to_string();
                if tx.send(UiEvent::Line(Some(line))).is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = tx.send(UiEvent::Line(None));
                break;
            }
        }
    }
}

fn print_consent_card(file: &PluginFileView) {
    println!("--- Plugin consent ---");
    println!("{} {}", file.identity, file.version);
    if !file.description.is_empty() {
        println!("{}", file.description);
    }
    println!("path: {}", file.path.display());
    println!("hash: {}", file.hash);
    println!("provides: {}", format_bits(file.provided, false));
    println!("requests: {}", format_bits(file.requested, true));
}

fn activate_next_card(
    queue: &mut VecDeque<PluginFileView>,
    current: &mut Option<PluginFileView>,
) -> bool {
    if current.is_some() {
        return false;
    }
    let Some(file) = queue.pop_front() else {
        return false;
    };
    print_consent_card(&file);
    *current = Some(file);
    true
}

fn render_pipe_prompt(consent_active: bool) {
    if consent_active {
        print!("{CONSENT_PROMPT}");
    } else {
        print!("> ");
    }
    let _ = io::stdout().flush();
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

fn print_plugins(manager: &Manager) {
    let files = manager.plugin_files();
    if files.is_empty() {
        println!("No plugin files in {}.", manager.plugins_dir().display());
    } else {
        println!("Plugins ({}):", files.len());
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
            println!(
                "  {} {} — {}",
                file.identity,
                file.version,
                state.join(", ")
            );
            if let Some(error) = &file.load_error {
                println!("    load error: {error}");
            }
        }
    }
    let invalid = manager.invalid_files();
    if !invalid.is_empty() {
        println!("Invalid plugin files ({}):", invalid.len());
        for bad in &invalid {
            println!("  {}: {}", bad.path.display(), bad.error);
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
        println!(
            "Running plugins without a current file ({}):",
            active_without_file.len()
        );
        for active in &active_without_file {
            let source = match active.source {
                SourceStatus::Present => "source present",
                SourceStatus::Missing => "source file missing",
                SourceStatus::Replaced => "source file replaced by another version",
            };
            println!(
                "  {} {} — running; {}",
                active.identity, active.version, source
            );
        }
    }
}

fn print_logs(manager: &Manager) {
    let logs = manager.logs();
    if logs.is_empty() {
        println!("(no host logs)");
    } else {
        for log in logs {
            println!("[{}] level {}: {}", log.plugin, log.level, log.message);
        }
    }
}

fn print_delete_outcome(outcome: DeleteOutcome) {
    match outcome {
        DeleteOutcome::Deleted(path) => println!("deleted {}", path.display()),
        DeleteOutcome::AlreadyMissing(path) => {
            println!("source already missing: {}", path.display());
        }
        DeleteOutcome::SkippedReplaced {
            path,
            expected_hash,
            found_hash,
        } => println!(
            "did not delete {}: file now contains hash {} (disabled version was {})",
            path.display(),
            found_hash,
            expected_hash
        ),
        DeleteOutcome::DeleteFailed { path, error } => {
            println!(
                "plugin disabled and unloaded, but deleting {} failed: {error}",
                path.display()
            );
        }
        DeleteOutcome::NoSource => {
            println!("plugin disabled; no source file found to delete");
        }
    }
}

fn accept_file(manager: &Manager, file: &PluginFileView) {
    match manager.accept_hash(&file.hash) {
        Ok(()) => match manager
            .plugin_files()
            .into_iter()
            .find(|current| current.hash == file.hash)
        {
            Some(current) if current.load_error.is_some() => println!(
                "Accepted {} {}, but it failed to load; see /plugins.",
                file.identity, file.version
            ),
            Some(current) if current.identity_disabled => println!(
                "Accepted {} {}; plugin remains disabled (use /enable {}).",
                file.identity, file.version, file.identity
            ),
            Some(current) if current.active => {
                println!("Accepted {} {} (active).", file.identity, file.version);
            }
            _ => println!("Accepted {} {}.", file.identity, file.version),
        },
        Err(error) => println!("accept failed: {error}"),
    }
}

fn deny_file(manager: &Manager, file: &PluginFileView) {
    match manager.deny_hash(&file.hash) {
        Ok(()) => {
            let older_active = manager
                .active_plugins()
                .iter()
                .any(|active| active.identity == file.identity);
            if older_active {
                println!(
                    "Denied {} {} (existing active version remains running).",
                    file.identity, file.version
                );
            } else {
                println!("Denied {} {}.", file.identity, file.version);
            }
        }
        Err(error) => println!("deny failed: {error}"),
    }
}

fn enable_identity(manager: &Manager, identity: &str) {
    match manager.enable_identity(identity) {
        Ok(()) => {
            if manager
                .active_plugins()
                .iter()
                .any(|active| active.identity == identity)
            {
                println!("Enabled {identity} (active).");
                return;
            }
            match manager
                .plugin_files()
                .into_iter()
                .find(|file| file.identity == identity)
            {
                Some(file) if file.decision == ConsentStatus::Pending => println!(
                    "Enabled {identity}; it still needs consent (use /accept {identity})."
                ),
                Some(file) if file.decision == ConsentStatus::Denied => println!(
                    "Enabled {identity}; its file is denied (use /accept {identity} first)."
                ),
                Some(file) if file.load_error.is_some() => {
                    println!("Enabled {identity}, but it failed to load; see /plugins.");
                }
                _ => println!("Enabled {identity}."),
            }
        }
        Err(error) => println!("enable failed: {error}"),
    }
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

fn handle_fs_event(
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

fn handle_command_or_chat(
    manager: &Manager,
    session_id: u64,
    line: &str,
    queue: &mut VecDeque<PluginFileView>,
    prompted: &mut HashSet<String>,
) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if !trimmed.starts_with('/') {
        match manager.send_session_message(session_id, trimmed) {
            Ok(results) if results.is_empty() => {
                println!("No chat plugin is enabled. Type /help for commands.");
            }
            Ok(results) => {
                for result in results {
                    match result.result {
                        Ok(bytes) => println!(
                            "{} {}: {}",
                            result.plugin,
                            result.version,
                            String::from_utf8_lossy(&bytes)
                        ),
                        Err(error) => {
                            println!("{} {}: error: {error}", result.plugin, result.version)
                        }
                    }
                }
            }
            Err(error) => println!("chat failed: {error}"),
        }
        return false;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or_default().to_ascii_lowercase();
    let argument = parts.next().map(str::trim).filter(|arg| !arg.is_empty());
    match command.as_str() {
        "/help" => print_help(),
        "/plugins" => print_plugins(manager),
        "/scan" => match manager.scan() {
            Ok(events) => {
                println!("Scan complete: {} change(s).", events.len());
                for event in events {
                    for message in handle_fs_event(manager, event, queue, prompted, false) {
                        println!("{message}");
                    }
                }
            }
            Err(error) => println!("Scan failed: {error}"),
        },
        "/accept" => match argument {
            Some(selector) => match resolve_file(manager, selector) {
                Ok(file) => accept_file(manager, &file),
                Err(error) => println!("accept: {error}"),
            },
            None => println!("Usage: /accept <plugin name or hash prefix>"),
        },
        "/deny" => match argument {
            Some(selector) => match resolve_file(manager, selector) {
                Ok(file) => deny_file(manager, &file),
                Err(error) => println!("deny: {error}"),
            },
            None => println!("Usage: /deny <plugin name or hash prefix>"),
        },
        "/enable" => match argument {
            Some(selector) => match resolve_identity(manager, selector) {
                Ok(identity) => enable_identity(manager, &identity),
                Err(error) => println!("enable: {error}"),
            },
            None => println!("Usage: /enable <plugin name>"),
        },
        "/disable" => match argument {
            Some(selector) => match resolve_identity(manager, selector) {
                Ok(identity) => match manager.disable_identity(&identity) {
                    Ok(()) => println!("Disabled {identity}."),
                    Err(error) => println!("disable failed: {error}"),
                },
                Err(error) => println!("disable: {error}"),
            },
            None => println!("Usage: /disable <plugin name>"),
        },
        "/delete" => match argument {
            Some(selector) => match resolve_identity(manager, selector) {
                Ok(identity) => match manager.disable_and_delete(&identity) {
                    Ok(outcome) => print_delete_outcome(outcome),
                    Err(error) => println!("delete failed: {error}"),
                },
                Err(error) => println!("delete: {error}"),
            },
            None => println!("Usage: /delete <plugin name>"),
        },
        "/logs" => print_logs(manager),
        "/quit" | "/exit" => return true,
        _ => println!("Unknown command {command}. Type /help."),
    }
    false
}

fn handle_consent_answer(
    manager: &Manager,
    card: &PluginFileView,
    answer: &str,
    prompted: &mut HashSet<String>,
) -> Option<()> {
    let answer = answer.trim().to_ascii_lowercase();
    match answer.as_str() {
        "" | "l" | "later" | "s" | "skip" => {
            prompted.remove(&card.hash);
            println!(
                "Left pending. Use /accept {} or /deny {} later.",
                card.identity, card.identity
            );
            Some(())
        }
        "y" | "yes" => {
            accept_file(manager, card);
            Some(())
        }
        "n" | "no" => {
            deny_file(manager, card);
            Some(())
        }
        _ => {
            println!("Answer y to accept, n to deny, or press Enter to decide later.");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut plugins_dir = std::env::var("MICROCHAT_PLUGINS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("plugins"));
    let mut data_dir = std::env::var("MICROCHAT_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("microchat-data"));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--plugins-dir" => {
                let Some(value) = args.next() else {
                    eprintln!("--plugins-dir requires a value");
                    std::process::exit(2);
                };
                plugins_dir = PathBuf::from(value);
            }
            "--data-dir" => {
                let Some(value) = args.next() else {
                    eprintln!("--data-dir requires a value");
                    std::process::exit(2);
                };
                data_dir = PathBuf::from(value);
            }
            "--help" | "-h" => {
                usage();
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                usage();
                std::process::exit(2);
            }
        }
    }
    let config =
        ManagerConfig::new(plugins_dir, data_dir).with_stable_interval(Duration::from_millis(60));
    let manager = match Manager::new(config) {
        Ok(manager) => Arc::new(manager),
        Err(error) => {
            eprintln!("failed to start host: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = manager.scan() {
        eprintln!("initial scan failed: {error}");
    }

    let files = manager.plugin_files();
    let pending = manager.pending_consent();
    let active_count = manager.active_plugins().len();
    let invalid_count = manager.invalid_files().len();
    if files.is_empty() && pending.is_empty() && active_count == 0 && invalid_count == 0 {
        println!(
            "Microchat watching {} — no plugins found. Type /help for commands.",
            manager.plugins_dir().display()
        );
    } else {
        println!(
            "Microchat watching {} — {} active, {} file(s), {} need consent. Type /help.",
            manager.plugins_dir().display(),
            active_count,
            files.len(),
            pending.len()
        );
    }
    if invalid_count > 0 {
        println!("{invalid_count} invalid plugin file(s); see /plugins.");
    }

    let mut consent_queue = VecDeque::new();
    let mut prompted = HashSet::new();
    for file in pending {
        enqueue_consent(file, &mut consent_queue, &mut prompted);
    }

    let mut terminal_guard = None;
    let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
    if is_tty {
        match TerminalGuard::enter() {
            Ok(guard) => terminal_guard = Some(guard),
            Err(error) => eprintln!("warning: interactive terminal setup failed: {error}"),
        }
    }
    let mut editor = if terminal_guard.is_some() {
        Some(LineEditor::new())
    } else {
        None
    };
    let interactive = editor.is_some();

    let mut current_consent: Option<PluginFileView> = None;
    activate_next_card(&mut consent_queue, &mut current_consent);

    let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
    let input_tx = ui_tx.clone();
    if interactive {
        thread::spawn(move || tty_input_loop(input_tx));
    } else {
        thread::spawn(move || line_input_loop(input_tx));
    }
    let watcher_tx = ui_tx.clone();
    let _watcher = match manager.watch(Duration::from_millis(500), move |event| {
        let _ = watcher_tx.send(UiEvent::Fs(event));
    }) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            eprintln!("failed to start plugin watcher: {error}");
            None
        }
    };
    drop(ui_tx);

    let session_id = manager.create_session("cli chat");
    if let Some(ed) = editor.as_mut() {
        ed.redraw(current_consent.is_some());
    } else {
        render_pipe_prompt(current_consent.is_some());
    }

    'main: while let Ok(event) = ui_rx.recv() {
        match event {
            UiEvent::Line(None) => {
                if let Some(ed) = editor.as_mut() {
                    ed.clear_block();
                }
                break;
            }
            UiEvent::Fs(event) => {
                let was_showing_consent = current_consent.is_some();
                let messages = handle_fs_event(
                    &manager,
                    event,
                    &mut consent_queue,
                    &mut prompted,
                    was_showing_consent,
                );
                let card_waiting = current_consent.is_none() && !consent_queue.is_empty();
                if !messages.is_empty() || card_waiting {
                    if let Some(ed) = editor.as_mut() {
                        ed.clear_block();
                        for message in messages {
                            println!("{message}");
                        }
                        if activate_next_card(&mut consent_queue, &mut current_consent) {
                            ed.reset_for_prompt_change();
                        }
                        ed.redraw(current_consent.is_some());
                    } else {
                        println!();
                        for message in messages {
                            println!("{message}");
                        }
                        activate_next_card(&mut consent_queue, &mut current_consent);
                        render_pipe_prompt(current_consent.is_some());
                    }
                }
            }
            UiEvent::Key(key) => {
                let Some(ed) = editor.as_mut() else {
                    continue;
                };
                let consent_active = current_consent.is_some();
                if ed.confirm_exit {
                    match key {
                        Key::CtrlC | Key::CtrlD => {
                            ed.clear_block();
                            break 'main;
                        }
                        Key::Escape => {
                            ed.confirm_exit = false;
                            ed.redraw(consent_active);
                        }
                        _ => {}
                    }
                    continue;
                }
                match key {
                    Key::CtrlC | Key::CtrlD => {
                        ed.completion_open = false;
                        ed.confirm_exit = true;
                        ed.redraw(consent_active);
                    }
                    Key::Escape => {
                        if ed.completion_open {
                            ed.completion_open = false;
                        } else {
                            ed.buffer.clear();
                        }
                        ed.redraw(consent_active);
                    }
                    Key::Tab => {
                        if !consent_active && completion_eligible(&ed.buffer) {
                            if ed.completion_open {
                                let matches = completion_matches(&ed.buffer);
                                if matches.len() == 1 {
                                    ed.buffer = matches[0].name.to_string();
                                    ed.completion_open = false;
                                }
                            } else {
                                ed.completion_open = true;
                            }
                            ed.redraw(false);
                        }
                    }
                    Key::Enter => {
                        if consent_active {
                            let card = current_consent.clone().expect("consent card active");
                            let answer = ed.take_buffer();
                            ed.clear_block();
                            if handle_consent_answer(&manager, &card, &answer, &mut prompted)
                                .is_some()
                            {
                                current_consent = None;
                                if activate_next_card(&mut consent_queue, &mut current_consent) {
                                    ed.reset_for_prompt_change();
                                }
                            }
                            ed.redraw(current_consent.is_some());
                        } else {
                            let line = ed.take_buffer();
                            ed.clear_block();
                            if handle_command_or_chat(
                                &manager,
                                session_id,
                                &line,
                                &mut consent_queue,
                                &mut prompted,
                            ) {
                                break 'main;
                            }
                            if activate_next_card(&mut consent_queue, &mut current_consent) {
                                ed.reset_for_prompt_change();
                            }
                            ed.redraw(current_consent.is_some());
                        }
                    }
                    Key::Backspace => {
                        if !ed.buffer.is_empty() {
                            ed.buffer.pop();
                            if ed.completion_open && !completion_eligible(&ed.buffer) {
                                ed.completion_open = false;
                            }
                            ed.redraw(consent_active);
                        }
                    }
                    Key::Char(ch) => {
                        ed.buffer.push(ch);
                        if ed.completion_open && !completion_eligible(&ed.buffer) {
                            ed.completion_open = false;
                        }
                        ed.redraw(consent_active);
                    }
                }
            }
            UiEvent::Line(Some(line)) => {
                if let Some(card) = current_consent.clone() {
                    if handle_consent_answer(&manager, &card, &line, &mut prompted).is_some() {
                        current_consent = None;
                        activate_next_card(&mut consent_queue, &mut current_consent);
                    }
                    render_pipe_prompt(current_consent.is_some());
                } else if handle_command_or_chat(
                    &manager,
                    session_id,
                    &line,
                    &mut consent_queue,
                    &mut prompted,
                ) {
                    break 'main;
                } else {
                    activate_next_card(&mut consent_queue, &mut current_consent);
                    render_pipe_prompt(current_consent.is_some());
                }
            }
        }
    }

    if interactive {
        println!();
    }
    drop(terminal_guard);
}
